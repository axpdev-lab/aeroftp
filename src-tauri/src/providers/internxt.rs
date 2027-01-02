//! Internxt Drive Storage Provider
//!
//! Implements StorageProvider for Internxt Drive using their REST API.
//! Uses client-side AES-256-CTR encryption (zero-knowledge).
//! File content is encrypted locally; filenames are stored as plainName (unencrypted).
//!
//! Auth flow:
//! 1. POST /drive/auth/login {email} → sKey (encrypted salt) + TFA flag
//! 2. Decrypt sKey with AppCryptoSecret → plaintext salt
//! 3. PBKDF2-SHA1(password, salt, 10000, 32) → password hash
//! 4. Encrypt hash with AppCryptoSecret → encrypted password
//! 5. POST /drive/auth/cli/login/access {email, password, tfa} → JWT + encrypted mnemonic
//! 6. Decrypt mnemonic with user password (AES-256-CBC, OpenSSL Salted__ format)
//! 7. BIP39 mnemonic → seed → per-file encryption keys
//!
//! Reference: github.com/internxt/rclone-adapter (Go, open-source)

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use aes::cipher::{KeyIvInit, StreamCipher};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures_util::future::BoxFuture;
use reqwest::header::CONTENT_TYPE;
use ripemd::Ripemd160;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use sha2::{Digest, Sha256, Sha512};
use std::collections::{HashMap, HashSet};

use super::types::InternxtConfig;
use super::{
    http_retry::{send_with_retry, send_with_retry_replayable, HttpRetryConfig},
    ProviderError, ProviderType, RemoteEntry, StorageInfo, StorageProvider,
};

// AES-256-CBC type alias (for mnemonic/salt decryption)
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;

// AES-256-CTR type alias (for file content encryption)
type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

/// Logging through tracing infrastructure (debug level to reduce noise)
fn internxt_log(msg: &str) {
    tracing::debug!(target: "internxt", "{}", msg);
}

/// Internxt API gateway: acts as a reverse proxy that routes requests:
/// - `gateway.internxt.com/drive/*` → `drive.internxt.com/*` (Drive REST API)
/// - `gateway.internxt.com/network/*` → `api.internxt.com/*` (Bridge/Network storage API)
///
/// Using the gateway simplifies the client to a single base URL for both APIs.
/// All `/drive/*` and `/network/*` prefixed paths in this file rely on this routing.
/// Reference: rclone-adapter uses the same gateway approach.
const GATEWAY: &str = "https://gateway.internxt.com";

/// Well-known application-level crypto secret, identical across all Internxt clients
/// (web, desktop, CLI, rclone adapter). Used for encrypting/decrypting the sKey (salt)
/// and password hash during the login flow. Not a vulnerability: this is public knowledge
/// and is hardcoded in Internxt's open-source SDK: https://github.com/niclas19/sdk
/// Changing this value would break compatibility with all Internxt clients.
const APP_CRYPTO_SECRET: &str = "6KYQBP847D4ATSFA";

/// OpenSSL "Salted__" prefix
const SALTED_PREFIX: &[u8] = b"Salted__";

/// What the CLI access endpoint's 402 means. The server answers it only after
/// accepting the credentials, so whatever fails next is not a credentials problem.
const PLAN_WITHOUT_CLI_ACCESS: &str =
    "this Internxt plan does not include CLI/WebDAV/Rclone access";

/// The error of a refused Internxt login step, `context` naming the step. Every
/// step reads the status the same way: only the server's own 401 blames the
/// credentials; a 402 or 403 is the plan or the account being refused; a 429 is
/// Internxt limiting logins, with the wait it asked for when it sent
/// `Retry-After`; anything else is a server failure.
fn internxt_login_refused(
    context: &str,
    status: reqwest::StatusCode,
    retry_after: Option<&str>,
    body: &str,
) -> ProviderError {
    // The gateway's setup refusal is an exact JSON code, not free-form text.
    // Other statuses retain their plan, rate-limit or server diagnosis.
    let setup_pending = matches!(status.as_u16(), 401 | 403)
        && serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .is_some_and(|value| {
                value.get("code").and_then(serde_json::Value::as_str) == Some("AccountSetupPending")
            });
    let detail = if setup_pending {
        format!(
            "{} ({}): Complete your Internxt account setup using the link sent to your email, then try again.",
            context, status
        )
    } else {
        format!(
            "{} ({}): {}",
            context,
            status,
            super::sanitize_api_error(body)
        )
    };
    match status.as_u16() {
        401 => ProviderError::AuthenticationFailed(detail),
        402 | 403 => ProviderError::PermissionDenied(detail),
        429 => {
            let wait = match retry_after.map(str::trim).filter(|raw| !raw.is_empty()) {
                Some(raw) => match super::retry_after::parse_retry_after_seconds(raw) {
                    Some(wait) => format!("retry in {} seconds", wait.as_secs()),
                    None => format!("retry after {}", &raw[..raw.floor_char_boundary(64)]),
                },
                None => "retry later".to_string(),
            };
            ProviderError::ServerError(format!(
                "{}: Internxt is limiting logins, {} ({}): {}",
                context,
                wait,
                status,
                super::sanitize_api_error(body)
            ))
        }
        _ => ProviderError::ServerError(detail),
    }
}

/// The `Retry-After` header of a login response, read before its body.
fn login_retry_after(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn internxt_auth_failure(context: &str, detail: &str) -> ProviderError {
    let clean = detail.trim();
    if clean.is_empty() {
        ProviderError::AuthenticationFailed(context.to_string())
    } else {
        ProviderError::AuthenticationFailed(format!("{}: {}", context, clean))
    }
}

// ─── Serde Helpers ──────────────────────────────────────────────────────────

/// Deserialize a Vec that might be null in JSON (treat null as empty vec)
fn deserialize_null_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    let opt: Option<Vec<T>> = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

// ─── API Response Types ────────────────────────────────────────────────────

/// Step 1: POST /drive/auth/login response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct LoginResponse {
    #[serde(rename = "hasKeys")]
    has_keys: bool,
    #[serde(rename = "sKey")]
    s_key: String,
    tfa: bool,
}

/// Step 2: POST /drive/auth/cli/login/access response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct AccessResponse {
    user: AccessUser,
    #[serde(default)]
    token: String,
    #[serde(rename = "newToken", default)]
    new_token: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct AccessUser {
    #[serde(default)]
    email: String,
    #[serde(rename = "userId", default)]
    user_id: String,
    #[serde(default)]
    mnemonic: String,
    #[serde(rename = "rootFolderId", default)]
    root_folder_id: String,
    #[serde(default)]
    bucket: String,
    #[serde(rename = "bridgeUser", default)]
    bridge_user: String,
    #[serde(default)]
    uuid: String,
    /// rootFolderUuid is available but rootFolderId (numeric) is used instead
    /// for backward compatibility with older API responses and the Bridge/Network API.
    #[serde(rename = "rootFolderUuid", default)]
    root_folder_uuid: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct InternxtFolder {
    uuid: String,
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(rename = "plainName", default)]
    plain_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "parentId", default)]
    parent_id: Option<serde_json::Value>,
    #[serde(rename = "parentUuid", default)]
    parent_uuid: Option<String>,
    #[serde(default)]
    bucket: Option<String>,
    #[serde(rename = "encryptVersion", default)]
    encrypt_version: Option<String>,
    #[serde(default)]
    deleted: Option<bool>,
    #[serde(default)]
    removed: Option<bool>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    size: Option<serde_json::Value>,
    #[serde(rename = "userId", default)]
    user_id: Option<serde_json::Value>,
    #[serde(default)]
    user: Option<serde_json::Value>,
    #[serde(default)]
    parent: Option<serde_json::Value>,
    #[serde(rename = "createdAt", default)]
    created_at: Option<String>,
    #[serde(rename = "updatedAt", default)]
    updated_at: Option<String>,
    #[serde(rename = "creationTime", default)]
    creation_time: Option<String>,
    #[serde(rename = "modificationTime", default)]
    modification_time: Option<String>,
    #[serde(rename = "type", default)]
    folder_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct InternxtFile {
    uuid: String,
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(rename = "fileId", default)]
    file_id: Option<String>,
    #[serde(rename = "plainName", default)]
    plain_name: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "type", default)]
    file_type: Option<String>,
    #[serde(default)]
    bucket: Option<String>,
    #[serde(rename = "userId", default)]
    user_id: Option<serde_json::Value>,
    #[serde(default)]
    user: Option<serde_json::Value>,
    #[serde(rename = "encryptVersion", default)]
    encrypt_version: Option<String>,
    /// Size can be number or string in API response
    #[serde(default)]
    size: Option<serde_json::Value>,
    #[serde(default)]
    deleted: Option<bool>,
    #[serde(default)]
    removed: Option<bool>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    shares: Option<serde_json::Value>,
    #[serde(default)]
    sharings: Option<serde_json::Value>,
    #[serde(default)]
    thumbnails: Option<serde_json::Value>,
    #[serde(rename = "createdAt", default)]
    created_at: Option<String>,
    #[serde(rename = "updatedAt", default)]
    updated_at: Option<String>,
    #[serde(rename = "creationTime", default)]
    creation_time: Option<String>,
    #[serde(rename = "modificationTime", default)]
    modification_time: Option<String>,
    #[serde(rename = "folderId", default)]
    folder_id: Option<serde_json::Value>,
    #[serde(rename = "folderUuid", default)]
    folder_uuid: Option<String>,
    #[serde(default)]
    folder: Option<serde_json::Value>,
}

/// Network file info (for download)
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct BucketFileInfo {
    bucket: Option<String>,
    index: String,
    size: i64,
    #[serde(default)]
    shards: Vec<ShardInfo>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct ShardInfo {
    index: i32,
    hash: String,
    url: String,
}

/// Upload start response
#[derive(Debug, Deserialize)]
struct StartUploadResp {
    uploads: Vec<UploadPart>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct UploadPart {
    index: i32,
    uuid: String,
    url: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_vec")]
    urls: Vec<String>,
    #[serde(rename = "UploadId", default)]
    upload_id: Option<String>,
}

/// Upload finish response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct FinishUploadResp {
    bucket: Option<String>,
    index: Option<String>,
    id: String,
}

/// Create file metadata response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct CreateMetaResponse {
    uuid: String,
    #[serde(rename = "plainName")]
    plain_name: Option<String>,
}

/// Create folder response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct CreateFolderResponse {
    uuid: String,
    #[serde(rename = "plainName")]
    plain_name: Option<String>,
}

/// User usage response
#[derive(Debug, Deserialize)]
struct UsageResponse {
    #[serde(rename = "drive")]
    drive: Option<i64>,
    #[serde(default)]
    total: Option<i64>,
}

/// User limit response
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct LimitResponse {
    #[serde(rename = "maxSpaceBytes")]
    max_space_bytes: i64,
}

// ─── Directory Cache ───────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct DirInfo {
    uuid: String,
}

// ─── Provider Struct ───────────────────────────────────────────────────────

/// Internxt Drive Storage Provider
pub struct InternxtProvider {
    config: InternxtConfig,
    client: reqwest::Client,
    connected: bool,
    account_id: Option<String>,
    /// JWT Bearer token for /drive/* endpoints (SecretString for memory zeroization)
    token: SecretString,
    /// Decrypted BIP39 mnemonic: never sent to frontend (SecretString for memory zeroization)
    mnemonic: SecretString,
    /// User's storage bucket ID
    bucket: String,
    /// BasicAuth header for /network/* endpoints: Basic base64(bridgeUser:sha256hex(userId))
    basic_auth: String,
    /// Root folder UUID
    root_folder_id: String,
    /// Current working directory path
    current_path: String,
    /// Current folder UUID
    current_folder_id: String,
    /// Base URL for /drive/* requests, the login included: the gateway (a local fixture in tests)
    api_base: String,
    /// Only local fixtures can replace the network gateway.
    #[cfg(test)]
    network_base_override: Option<String>,
    /// Cache: path → DirInfo (uuid, name)
    /// M3: Capped at DIR_CACHE_MAX_ENTRIES to prevent unbounded memory growth
    dir_cache: HashMap<String, DirInfo>,
    /// HTTP retry configuration for 429/5xx handling
    #[allow(dead_code)]
    retry_config: HttpRetryConfig,
}

/// M3: Maximum number of cached directory entries to prevent unbounded memory growth.
const DIR_CACHE_MAX_ENTRIES: usize = 10_000;

/// Page size asked of the cursor-paginated folder content routes; the server
/// accepts 50 to 1000, and rclone-adapter asks the maximum too.
const CONTENT_PAGE_LIMIT: u32 = 1000;

/// The cursors a folder content listing has followed. A server that hands one
/// back again would loop the listing forever, so that is an error, never an end.
#[derive(Default)]
struct CursorTrail {
    seen: HashSet<String>,
}

impl CursorTrail {
    /// The cursor of the next page to read, or `None` when `next` says the
    /// listing of `kind` (`folders` or `files`) is complete.
    fn follow(
        &mut self,
        kind: &str,
        next: Option<String>,
    ) -> Result<Option<String>, ProviderError> {
        match next {
            None => Ok(None),
            Some(cursor) if self.seen.insert(cursor.clone()) => Ok(Some(cursor)),
            Some(_) => Err(ProviderError::ServerError(format!(
                "List {} failed: the server repeated a page cursor, so the listing cannot be completed",
                kind
            ))),
        }
    }
}

impl InternxtProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: InternxtConfig) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(crate::providers::AEROFTP_USER_AGENT)
            .connect_timeout(crate::providers::http_limits::limit(
                std::time::Duration::from_secs(30),
            ))
            .read_timeout(crate::providers::http_limits::limit(
                crate::providers::http_limits::READ_TIMEOUT,
            ))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            client,
            connected: false,
            account_id: None,
            token: SecretString::from(String::new()),
            mnemonic: SecretString::from(String::new()),
            bucket: String::new(),
            basic_auth: String::new(),
            api_base: GATEWAY.to_string(),
            #[cfg(test)]
            network_base_override: None,
            root_folder_id: String::new(),
            current_path: "/".to_string(),
            current_folder_id: String::new(),
            dir_cache: HashMap::new(),
            retry_config: HttpRetryConfig::default(),
        }
    }

    /// M3: Insert into dir_cache with eviction when cap is reached.
    fn dir_cache_insert(&mut self, key: String, value: DirInfo) {
        if self.dir_cache.len() >= DIR_CACHE_MAX_ENTRIES {
            internxt_log("dir_cache reached cap, evicting all entries");
            self.dir_cache.clear();
        }
        self.dir_cache.insert(key, value);
    }

    // ─── OpenSSL AES-256-CBC Crypto ────────────────────────────────────

    /// Derive AES-256 key and IV from secret + salt using 3 rounds of MD5
    /// (OpenSSL EVP_BytesToKey compatible)
    fn openssl_key_iv(secret: &[u8], salt: &[u8]) -> ([u8; 32], [u8; 16]) {
        use md5::{Digest as Md5Digest, Md5};
        let mut md5_hashes: Vec<Vec<u8>> = Vec::with_capacity(3);
        let mut digest_input = Vec::new();
        digest_input.extend_from_slice(secret);
        digest_input.extend_from_slice(salt);

        for i in 0..3 {
            let mut hasher = Md5::new();
            if i == 0 {
                hasher.update(&digest_input);
            } else {
                hasher.update(&md5_hashes[i - 1]);
                hasher.update(&digest_input);
            }
            md5_hashes.push(hasher.finalize().to_vec());
        }

        let mut key = [0u8; 32];
        key[..16].copy_from_slice(&md5_hashes[0]);
        key[16..].copy_from_slice(&md5_hashes[1]);
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&md5_hashes[2]);
        (key, iv)
    }

    /// Decrypt OpenSSL "Salted__" AES-256-CBC hex-encoded ciphertext
    fn decrypt_text_with_key(encrypted_hex: &str, secret: &str) -> Result<String, ProviderError> {
        let ciphertext = hex::decode(encrypted_hex).map_err(|e| {
            ProviderError::AuthenticationFailed(format!("Failed to decode hex: {}", e))
        })?;

        if ciphertext.len() < 16 {
            return Err(ProviderError::AuthenticationFailed(
                "Ciphertext too short".to_string(),
            ));
        }

        if &ciphertext[..8] != SALTED_PREFIX {
            return Err(ProviderError::AuthenticationFailed(
                "Missing OpenSSL Salted__ prefix".to_string(),
            ));
        }

        let salt = &ciphertext[8..16];
        let encrypted_content = &ciphertext[16..];

        if encrypted_content.len() % 16 != 0 {
            return Err(ProviderError::AuthenticationFailed(
                "Ciphertext not aligned to block size".to_string(),
            ));
        }

        let (key, iv) = Self::openssl_key_iv(secret.as_bytes(), salt);

        let mut buf = encrypted_content.to_vec();
        let decryptor = Aes256CbcDec::new_from_slices(&key, &iv).map_err(|e| {
            ProviderError::AuthenticationFailed(format!(
                "Failed to create AES-CBC decryptor: {}",
                e
            ))
        })?;

        use aes::cipher::BlockDecryptMut;
        let decrypted = decryptor
            .decrypt_padded_mut::<aes::cipher::block_padding::Pkcs7>(&mut buf)
            .map_err(|e| {
                ProviderError::AuthenticationFailed(format!("AES-CBC decryption failed: {}", e))
            })?;

        String::from_utf8(decrypted.to_vec()).map_err(|e| {
            ProviderError::AuthenticationFailed(format!("Decrypted text is not valid UTF-8: {}", e))
        })
    }

    /// Encrypt plaintext with AES-256-CBC in OpenSSL Salted__ format → hex
    fn encrypt_text_with_key(plaintext: &str, secret: &str) -> Result<String, ProviderError> {
        use rand::RngCore;
        let mut salt = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut salt);

        let (key, iv) = Self::openssl_key_iv(secret.as_bytes(), &salt);

        let encryptor = Aes256CbcEnc::new_from_slices(&key, &iv).map_err(|e| {
            ProviderError::AuthenticationFailed(format!(
                "Failed to create AES-CBC encryptor: {}",
                e
            ))
        })?;

        use aes::cipher::BlockEncryptMut;
        // Allocate buffer with padding space
        let block_size = 16;
        let padding_len = block_size - (plaintext.len() % block_size);
        let mut buf = vec![0u8; plaintext.len() + padding_len];
        buf[..plaintext.len()].copy_from_slice(plaintext.as_bytes());
        let padded = encryptor
            .encrypt_padded_mut::<aes::cipher::block_padding::Pkcs7>(&mut buf, plaintext.len())
            .map_err(|e| {
                ProviderError::AuthenticationFailed(format!("AES-CBC encryption failed: {}", e))
            })?;

        let mut result = Vec::with_capacity(8 + 8 + padded.len());
        result.extend_from_slice(SALTED_PREFIX);
        result.extend_from_slice(&salt);
        result.extend_from_slice(padded);

        Ok(hex::encode(result))
    }

    /// Decrypt text using the default AppCryptoSecret
    fn decrypt_text(encrypted_hex: &str) -> Result<String, ProviderError> {
        Self::decrypt_text_with_key(encrypted_hex, APP_CRYPTO_SECRET)
    }

    /// Encrypt text using the default AppCryptoSecret
    fn encrypt_text(plaintext: &str) -> Result<String, ProviderError> {
        Self::encrypt_text_with_key(plaintext, APP_CRYPTO_SECRET)
    }

    /// Hash password: PBKDF2-SHA1(password, salt_hex, 10000, 32) → hex
    fn pass_to_hash(password: &str, salt_hex: &str) -> Result<String, ProviderError> {
        let salt = hex::decode(salt_hex).map_err(|e| {
            ProviderError::AuthenticationFailed(format!("Failed to decode salt hex: {}", e))
        })?;

        let mut hash = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), &salt, 10_000, &mut hash);
        Ok(hex::encode(hash))
    }

    /// Encrypt password hash for the login flow:
    /// 1. Decrypt encrypted salt with AppCryptoSecret
    /// 2. PBKDF2-SHA1(password, salt, 10000) → hash
    /// 3. Encrypt hash with AppCryptoSecret
    fn encrypt_password_hash(
        password: &str,
        encrypted_salt: &str,
    ) -> Result<String, ProviderError> {
        let salt = Self::decrypt_text(encrypted_salt)?;
        let hash = Self::pass_to_hash(password, &salt)?;
        Self::encrypt_text(&hash)
    }

    // ─── File Encryption (AES-256-CTR) ─────────────────────────────────

    /// Generate BIP39 seed from mnemonic
    fn mnemonic_to_seed(mnemonic: &str) -> Vec<u8> {
        // BIP39 seed: PBKDF2-SHA512(mnemonic, "mnemonic", 2048, 64)
        let mut seed = [0u8; 64];
        pbkdf2::pbkdf2_hmac::<Sha512>(mnemonic.as_bytes(), b"mnemonic", 2048, &mut seed);
        seed.to_vec()
    }

    /// SHA-512(key || data)
    fn get_file_deterministic_key(key: &[u8], data: &[u8]) -> Vec<u8> {
        let mut hasher = Sha512::new();
        hasher.update(key);
        hasher.update(data);
        hasher.finalize().to_vec()
    }

    /// Derive per-file bucket key from mnemonic + bucket ID.
    /// Reverse-engineered from rclone adapter: bucket_id is typically hex-encoded,
    /// but some accounts may have non-hex IDs. Fallback to raw bytes if hex decode fails.
    /// TODO: validate with official test vectors once Internxt publishes them
    fn generate_file_bucket_key(mnemonic: &str, bucket_id: &str) -> Result<Vec<u8>, ProviderError> {
        let seed = Self::mnemonic_to_seed(mnemonic);
        // Try hex decode first; if bucket_id contains non-hex chars, use raw bytes
        let bucket_bytes = match hex::decode(bucket_id) {
            Ok(bytes) => bytes,
            Err(_) => {
                tracing::debug!(target: "internxt", "Bucket ID '{}' is not valid hex, using raw bytes", bucket_id);
                bucket_id.as_bytes().to_vec()
            }
        };
        Ok(Self::get_file_deterministic_key(&seed, &bucket_bytes))
    }

    /// Derive per-file AES-256-CTR key and IV from mnemonic + bucket + index.
    /// Key derivation chain: BIP39(mnemonic) → seed → SHA-512(seed, bucket) → bucket_key
    /// → SHA-512(bucket_key[..32], index) → (key[..32], iv = index[..16])
    /// TODO: validate with official test vectors once Internxt publishes them
    fn generate_file_key(
        mnemonic: &str,
        bucket_id: &str,
        index_hex: &str,
    ) -> Result<([u8; 32], [u8; 16]), ProviderError> {
        let bucket_key = Self::generate_file_bucket_key(mnemonic, bucket_id)?;
        let index_bytes = hex::decode(index_hex)
            .map_err(|e| ProviderError::Other(format!("Failed to decode file index: {}", e)))?;

        let det_key = Self::get_file_deterministic_key(&bucket_key[..32], &index_bytes);
        let mut key = [0u8; 32];
        key.copy_from_slice(&det_key[..32]);

        let mut iv = [0u8; 16];
        let iv_len = index_bytes.len().min(16);
        iv[..iv_len].copy_from_slice(&index_bytes[..iv_len]);

        Ok((key, iv))
    }

    /// Decrypt file content using AES-256-CTR
    fn decrypt_file_content(
        data: &[u8],
        key: &[u8; 32],
        iv: &[u8; 16],
    ) -> Result<Vec<u8>, ProviderError> {
        let mut buf = data.to_vec();
        let mut cipher = Aes256Ctr::new(key.into(), iv.into());
        cipher.apply_keystream(&mut buf);
        Ok(buf)
    }

    /// Encrypt file content using AES-256-CTR
    fn encrypt_file_content(
        data: &[u8],
        key: &[u8; 32],
        iv: &[u8; 16],
    ) -> Result<Vec<u8>, ProviderError> {
        // CTR mode: encryption = decryption
        Self::decrypt_file_content(data, key, iv)
    }

    // ─── API Helpers ───────────────────────────────────────────────────

    /// Make authenticated request to /drive/* endpoints (Bearer token).
    /// The `/drive/` prefix is part of the gateway routing convention (see GATEWAY doc).
    fn drive_request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}/drive{}", self.api_base, path);
        self.client
            .request(method, &url)
            .header(
                "Authorization",
                format!("Bearer {}", self.token.expose_secret()),
            )
            .header("internxt-client", "aeroftp")
            .header("internxt-version", "v1.0.436")
    }

    /// Move the file or folder `uuid` (`kind` is `files` or `folders`) into
    /// the folder `folder_uuid`. `lands_at` is the path it takes there, the
    /// one a 409 names.
    async fn move_item(
        &mut self,
        kind: &str,
        uuid: &str,
        folder_uuid: &str,
        lands_at: &str,
    ) -> Result<(), ProviderError> {
        let payload = serde_json::json!({ "destinationFolder": folder_uuid });
        let path = format!("/{kind}/{uuid}");
        let resp = self
            .send_with_reauth(|this| {
                this.drive_request(reqwest::Method::PATCH, &path)
                    .header(CONTENT_TYPE, "application/json")
                    .json(&payload)
            })
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(rename_refused("Move", status, &body, lands_at));
        }
        Ok(())
    }

    /// Rename the file or folder `uuid` (`kind` is `files` or `folders`) to
    /// `name` in the folder it is in; `lands_at` is the path a 409 names.
    async fn rename_item(
        &mut self,
        kind: &str,
        uuid: &str,
        name: &str,
        lands_at: &str,
    ) -> Result<(), ProviderError> {
        let payload = if kind == "files" {
            let (plain_name, file_type) = Self::split_name_ext(name);
            let mut payload = serde_json::json!({ "plainName": plain_name });
            if !file_type.is_empty() {
                payload["type"] = serde_json::Value::String(file_type);
            }
            payload
        } else {
            serde_json::json!({ "plainName": name })
        };
        let path = format!("/{kind}/{uuid}/meta");
        let resp = self
            .send_with_reauth(|this| {
                this.drive_request(reqwest::Method::PUT, &path)
                    .header(CONTENT_TYPE, "application/json")
                    .json(&payload)
            })
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(rename_refused("Rename", status, &body, lands_at));
        }
        Ok(())
    }

    /// Make authenticated request to /network/* endpoints (Basic auth).
    /// Network endpoints always use GATEWAY (gateway.internxt.com/network/* → api.internxt.com/*),
    /// whatever `api_base` the /drive/* requests use.
    /// This is because the Bridge/Network API only accepts Basic auth via the gateway.
    fn network_request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        #[cfg(not(test))]
        let base = GATEWAY;
        #[cfg(test)]
        let base = self.network_base_override.as_deref().unwrap_or(GATEWAY);
        let url = format!("{base}/network{path}");
        self.client
            .request(method, &url)
            .header("Authorization", &self.basic_auth)
            .header("internxt-client", "aeroftp")
            .header("internxt-version", "1.0")
    }

    /// Compute BasicAuth header: Basic base64(bridgeUser:sha256hex(userId)).
    /// This format is derived from the rclone adapter source code. The Bridge API
    /// expects SHA-256 of the userId as the password component, not the raw userId.
    /// TODO: verify this matches official Bridge API docs if they become available
    fn compute_basic_auth(bridge_user: &str, user_id: &str) -> String {
        let hash = hex::encode(Sha256::digest(user_id.as_bytes()));
        let creds = format!("{}:{}", bridge_user, hash);
        format!("Basic {}", BASE64.encode(creds.as_bytes()))
    }

    // ─── Path Resolution ───────────────────────────────────────────────

    /// The uuid of the folder at `path`, for a read: each name matched
    /// exactly first, and in another letter case as the fallback.
    async fn resolve_folder_uuid(&mut self, path: &str) -> Result<String, ProviderError> {
        self.resolve_folder(path, true).await
    }

    /// The uuid of the folder at `path` with every name matched exactly, for
    /// a step that changes or destroys what it finds: `rmdir /docs` beside
    /// only `Docs` removed `Docs`, and `rm /docs/x` deleted `Docs/x`. The
    /// cache is trusted, because only exact matches are ever written to it.
    async fn resolve_folder_uuid_exact(&mut self, path: &str) -> Result<String, ProviderError> {
        self.resolve_folder(path, false).await
    }

    /// Whether the folder at `resolved` is cached, that is, was resolved
    /// with every name matched exactly: a folder under it may be cached
    /// under its path. A listing, mkdir or rename under a path resolved
    /// through the fallback caches nothing, or the path of another folder
    /// would hold its children's ids.
    fn is_cached_exactly(&self, resolved: &str) -> bool {
        resolved == "/" || self.dir_cache.contains_key(resolved)
    }

    /// Resolve a virtual path to a folder UUID, navigating from root. Only
    /// exact matches are cached, and nothing below a name matched in another
    /// case: a spelling the fallback resolved (`cd /docs` beside only `Docs`)
    /// kept the uuid of `Docs` after another client made a real `docs`, and
    /// `rm -r /docs` emptied `Docs`.
    async fn resolve_folder(
        &mut self,
        path: &str,
        other_case: bool,
    ) -> Result<String, ProviderError> {
        let normalized = Self::normalize_path(path);

        // Check cache
        if let Some(info) = self.dir_cache.get(&normalized) {
            return Ok(info.uuid.clone());
        }

        // Root
        if normalized == "/" {
            return Ok(self.root_folder_id.clone());
        }

        // Walk path segments from root
        let mut current_uuid = self.root_folder_id.clone();
        let mut current_path = String::from("/");
        let mut exact_so_far = true;

        for segment in normalized.trim_matches('/').split('/') {
            if segment.is_empty() {
                continue;
            }

            // Check cache for this intermediate path
            let check_path = if current_path == "/" {
                format!("/{}", segment)
            } else {
                format!("{}/{}", current_path, segment)
            };

            if let Some(info) = self.dir_cache.get(&check_path) {
                current_uuid = info.uuid.clone();
                current_path = check_path;
                continue;
            }

            // List folders in current_uuid to find segment
            let found = self
                .find_subfolder(&current_uuid, segment, other_case)
                .await?;
            match found {
                Some((uuid, exact)) => {
                    exact_so_far &= exact;
                    if exact_so_far {
                        self.dir_cache_insert(check_path.clone(), DirInfo { uuid: uuid.clone() });
                    }
                    current_uuid = uuid;
                    current_path = check_path;
                }
                None => {
                    return Err(ProviderError::NotFound(path.to_string()));
                }
            }
        }

        Ok(current_uuid)
    }

    /// Find a subfolder by name within a parent folder: the name as spelled
    /// first, on every page, and when `other_case`, another letter case as
    /// the fallback. Internxt is taken to keep `Docs` and `docs` as two
    /// folders (as rclone lists it), and the first match ignoring the case
    /// walked `/docs` into `Docs` when it was listed first. Returns the uuid
    /// and whether the name matched exactly.
    async fn find_subfolder(
        &mut self,
        parent_uuid: &str,
        name: &str,
        other_case: bool,
    ) -> Result<Option<(String, bool)>, ProviderError> {
        let mut trail = CursorTrail::default();
        let mut cursor: Option<String> = None;
        let mut fallback = None;
        loop {
            let (folders, next) = self
                .content_page::<InternxtFolder>(parent_uuid, "folders", cursor.as_deref())
                .await?;

            for folder in &folders {
                let folder_name = folder
                    .plain_name
                    .as_deref()
                    .or(folder.name.as_deref())
                    .unwrap_or("");
                if folder_name == name {
                    return Ok(Some((folder.uuid.clone(), true)));
                }
                if other_case && fallback.is_none() && folder_name.eq_ignore_ascii_case(name) {
                    fallback = Some((folder.uuid.clone(), false));
                }
            }

            match trail.follow("folders", next)? {
                Some(next) => cursor = Some(next),
                None => return Ok(fallback),
            }
        }
    }

    /// Delete the file `uuid`.
    async fn delete_file_by_uuid(&mut self, uuid: &str) -> Result<(), ProviderError> {
        let resp = self
            .send_with_reauth(|this| {
                this.drive_request(reqwest::Method::DELETE, &format!("/files/{}", uuid))
            })
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Delete failed ({}): {}",
                status,
                super::sanitize_api_error(&body)
            )));
        }
        Ok(())
    }

    /// Delete the folder `uuid`, found at `resolved`.
    async fn delete_folder_by_uuid(
        &mut self,
        uuid: &str,
        resolved: &str,
    ) -> Result<(), ProviderError> {
        let sent = self
            .send_with_reauth(|this| {
                this.drive_request(reqwest::Method::DELETE, &format!("/folders/{}", uuid))
            })
            .await;
        // Whatever the answer, not only the folder's own id: every folder
        // cached under it is gone with it, under every capitalization.
        super::forget_cached_subtree_ignoring_case(&mut self.dir_cache, resolved);
        let resp = sent?;

        if !resp.status().is_success() && resp.status().as_u16() != 204 {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Delete folder failed ({}): {}",
                status,
                super::sanitize_api_error(&body)
            )));
        }
        Ok(())
    }

    /// Delete the folder `uuid`, found at `resolved`, after everything in it,
    /// each item by the uuid its folder's listing gives. By path, the
    /// listing and the deletes resolved `resolved` again through the cache,
    /// and a spelling the fallback had cached there emptied another folder.
    /// Delete the folder `uuid` (at `resolved`) and everything in it, going
    /// down by the uuids its listings give. `met` holds the uuids this delete
    /// must never reach again: the folders above `resolved` and every folder
    /// already entered. A listing that names one of them as a subfolder, a
    /// subfolder of another parent, or a name that is not a plain child
    /// would take the delete outside the folder (a listing of `/docs` that
    /// named the drive root deleted the root's files and never ended), so
    /// the delete fails before it deletes anything that listing holds.
    async fn remove_folder_tree(
        &mut self,
        uuid: &str,
        resolved: &str,
        met: &mut HashSet<String>,
    ) -> Result<(), ProviderError> {
        met.insert(uuid.to_string());
        let mut files = Vec::new();
        let mut trail = CursorTrail::default();
        let mut cursor: Option<String> = None;
        loop {
            let (page, next) = self
                .content_page::<InternxtFile>(uuid, "files", cursor.as_deref())
                .await?;
            files.extend(
                page.into_iter()
                    .filter(|f| !matches!(f.status.as_deref(), Some("TRASHED" | "DELETED")))
                    .map(|f| f.uuid),
            );
            match trail.follow("files", next)? {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        let mut folders = Vec::new();
        let mut trail = CursorTrail::default();
        let mut cursor: Option<String> = None;
        loop {
            let (page, next) = self
                .content_page::<InternxtFolder>(uuid, "folders", cursor.as_deref())
                .await?;
            folders.extend(
                page.into_iter()
                    .filter(|f| !matches!(f.status.as_deref(), Some("TRASHED" | "DELETED")))
                    .map(|f| {
                        let name = f.plain_name.or(f.name).unwrap_or_default();
                        (f.uuid, name, f.parent_uuid)
                    }),
            );
            match trail.follow("folders", next)? {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }

        // Named twice, deleted once: a second delete of the same uuid fails
        // on an item that is already gone.
        let mut seen = HashSet::new();
        files.retain(|file| seen.insert(file.clone()));
        let mut seen = HashSet::new();
        folders.retain(|(folder, _, _)| seen.insert(folder.clone()));
        let mut children = Vec::with_capacity(folders.len());
        for (folder, name, parent) in folders {
            let path = format!("{}/{name}", resolved.trim_end_matches('/'));
            // The folder goes by its uuid, so its name only labels it: a
            // folder named `..` that this folder holds is inside it.
            if met.contains(&folder) {
                let step = crate::sync_core::WalkStep::LoopsBack;
                return Err(crate::sync_core::refused_removal(resolved, &path, step));
            }
            if parent.as_deref().is_some_and(|parent| parent != uuid) {
                let step = crate::sync_core::WalkStep::OutsideRoot;
                return Err(crate::sync_core::refused_removal(resolved, &path, step));
            }
            children.push((folder, path));
        }

        for file in files {
            self.delete_file_by_uuid(&file).await?;
        }
        for (folder, path) in children {
            Box::pin(self.remove_folder_tree(&folder, &path, met)).await?;
        }
        self.delete_folder_by_uuid(uuid, resolved).await
    }

    /// Read one page of `GET /folders/v2/content/{folder_uuid}/{kind}`, `kind`
    /// being `folders` or `files`: its items and the cursor of the next page,
    /// `None` on the last one. These cursor routes replace the deprecated
    /// offset ones (`/folders/content/...`, drive-server-wip #1163).
    async fn content_page<T: serde::de::DeserializeOwned>(
        &mut self,
        folder_uuid: &str,
        kind: &str,
        cursor: Option<&str>,
    ) -> Result<(Vec<T>, Option<String>), ProviderError> {
        let url = Self::content_page_url(folder_uuid, kind, cursor);
        tracing::debug!(target: "internxt", "[LIST {}] GET {}/drive{}", kind, self.api_base, url);

        let resp = self
            .send_with_reauth(|this| this.drive_request(reqwest::Method::GET, &url))
            .await?;

        let status = resp.status();
        tracing::debug!(target: "internxt", "[LIST {}] Status: {}", kind, status);
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            tracing::debug!(target: "internxt", "[LIST {}] Error body: {}", kind, &body[..body.floor_char_boundary(200)]);
            return Err(ProviderError::ServerError(format!(
                "List {} failed ({}): {}",
                kind,
                status,
                super::sanitize_api_error(&body)
            )));
        }

        let raw = resp.text().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to read {} response: {}", kind, e))
        })?;
        tracing::debug!(target: "internxt", "[LIST {}] Response ({} bytes): {}", kind, raw.len(), &raw[..raw.floor_char_boundary(200)]);
        Self::parse_content_page(&raw, kind)
    }

    /// The drive path of a folder content page. The cursor is base64 (`+`, `/`,
    /// `=`), so it goes out form-encoded.
    fn content_page_url(folder_uuid: &str, kind: &str, cursor: Option<&str>) -> String {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("limit", &CONTENT_PAGE_LIMIT.to_string())
            .append_pair("order", "ASC");
        if let Some(cursor) = cursor {
            query.append_pair("cursor", cursor);
        }
        format!(
            "/folders/v2/content/{}/{}?{}",
            folder_uuid,
            kind,
            query.finish()
        )
    }

    /// Parse a folder content page. The `kind` array is required, since a page
    /// without it is not an empty folder; `nextCursor` is a string, or null
    /// (or absent) on the last page.
    fn parse_content_page<T: serde::de::DeserializeOwned>(
        raw: &str,
        kind: &str,
    ) -> Result<(Vec<T>, Option<String>), ProviderError> {
        let invalid = |detail: String| {
            ProviderError::ServerError(format!("Failed to parse {}: {}", kind, detail))
        };
        let mut page: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(raw).map_err(|e| invalid(e.to_string()))?;
        let items = page
            .remove(kind)
            .ok_or_else(|| invalid(format!("the page has no {} array", kind)))?;
        let items: Vec<T> = serde_json::from_value(items).map_err(|e| invalid(e.to_string()))?;
        let next = match page.remove("nextCursor") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(cursor)) if cursor.is_empty() => None,
            Some(serde_json::Value::String(cursor)) => Some(cursor),
            Some(other) => return Err(invalid(format!("nextCursor is not a string: {}", other))),
        };
        Ok((items, next))
    }

    /// Normalize path: ensure leading /, remove trailing /, collapse //, resolve . and ..
    fn normalize_path(path: &str) -> String {
        // Spaces are part of a name: ` a` and `a ` are not `a`.
        if path.is_empty() || path == "." || path == "/" {
            return "/".to_string();
        }

        let mut segments: Vec<&str> = Vec::new();
        for seg in path.split('/') {
            match seg {
                "" | "." => continue,
                ".." => {
                    segments.pop();
                }
                s => segments.push(s),
            }
        }

        if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        }
    }

    /// Resolve path relative to current directory
    fn resolve_path(&self, path: &str) -> String {
        if path.starts_with('/') {
            Self::normalize_path(path)
        } else if path == ".." {
            let parts: Vec<&str> = self.current_path.trim_matches('/').split('/').collect();
            if parts.len() <= 1 {
                "/".to_string()
            } else {
                format!("/{}", parts[..parts.len() - 1].join("/"))
            }
        } else {
            let base = if self.current_path == "/" {
                String::new()
            } else {
                self.current_path.clone()
            };
            Self::normalize_path(&format!("{}/{}", base, path))
        }
    }

    /// Extract parent path and filename from a path
    fn split_path(path: &str) -> (&str, &str) {
        let normalized = path.trim_end_matches('/');
        match normalized.rfind('/') {
            Some(0) => ("/", &normalized[1..]),
            Some(pos) => (&normalized[..pos], &normalized[pos + 1..]),
            None => ("/", normalized),
        }
    }

    /// Find a file by name in a folder, returns (uuid, file_id, bucket): the
    /// name as spelled first, on every page, and another letter case as the
    /// fallback. The first match ignoring the case resolved `report.pdf` to
    /// a `Report.pdf` listed before it.
    async fn find_file_in_folder(
        &mut self,
        folder_uuid: &str,
        filename: &str,
    ) -> Result<Option<(String, String, String)>, ProviderError> {
        self.find_file_matching(folder_uuid, filename, true).await
    }

    /// [`Self::find_file_in_folder`] without the fallback to another letter
    /// case, for a step that destroys what it finds: an upload of `a.txt`
    /// beside only `A.txt` deleted `A.txt` first, and `rm /a.txt` deleted it.
    async fn find_exact_file_in_folder(
        &mut self,
        folder_uuid: &str,
        filename: &str,
    ) -> Result<Option<(String, String, String)>, ProviderError> {
        self.find_file_matching(folder_uuid, filename, false).await
    }

    /// The file named `filename` in `folder_uuid`: the exact name first, and
    /// when `other_case`, another letter case as the fallback.
    async fn find_file_matching(
        &mut self,
        folder_uuid: &str,
        filename: &str,
        other_case: bool,
    ) -> Result<Option<(String, String, String)>, ProviderError> {
        let mut trail = CursorTrail::default();
        let mut cursor: Option<String> = None;
        let mut fallback = None;
        loop {
            let (files, next) = self
                .content_page::<InternxtFile>(folder_uuid, "files", cursor.as_deref())
                .await?;

            for file in &files {
                let fname = Self::get_filename(file);
                let exact = fname == filename;
                if exact
                    || (other_case && fallback.is_none() && fname.eq_ignore_ascii_case(filename))
                {
                    let found = (
                        file.uuid.clone(),
                        file.file_id.clone().unwrap_or_default(),
                        file.bucket.clone().unwrap_or_else(|| self.bucket.clone()),
                    );
                    if exact {
                        return Ok(Some(found));
                    }
                    fallback = Some(found);
                }
            }

            match trail.follow("files", next)? {
                Some(next) => cursor = Some(next),
                None => return Ok(fallback),
            }
        }
    }

    /// Get display filename from file entry
    /// Extract size from serde_json::Value (handles both number and string)
    fn extract_size(val: &Option<serde_json::Value>) -> u64 {
        match val {
            Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
            Some(serde_json::Value::String(s)) => s.parse::<u64>().unwrap_or(0),
            _ => 0,
        }
    }

    fn get_filename(file: &InternxtFile) -> String {
        let base = file
            .plain_name
            .as_deref()
            .or(file.name.as_deref())
            .unwrap_or("unnamed");
        let ext = file.file_type.as_deref().unwrap_or("");
        if ext.is_empty() {
            base.to_string()
        } else {
            format!("{}.{}", base, ext)
        }
    }

    /// Fallback auth on the gateway's web login, /drive/auth/login/access, which has
    /// no CLI tier restriction (the CLI access endpoint answers 402 on free plans).
    /// It used to go to api.internxt.com, a legacy host whose /drive/* paths now hang
    /// until nginx answers 504; every official client uses the gateway.
    /// `cli_refusal` is what the CLI access endpoint answered with its 402.
    async fn connect_web_auth(
        &mut self,
        email: &str,
        password: &str,
        tfa: &str,
        s_key: &str,
        cli_refusal: &str,
    ) -> Result<(), ProviderError> {
        let plan_refused = format!(
            "{} (the CLI login answered 402: {})",
            PLAN_WITHOUT_CLI_ACCESS, cli_refusal
        );
        internxt_log(&format!(
            "[WEB AUTH] Trying {} /drive/auth/login/access...",
            self.api_base
        ));

        // Re-use sKey from step 1 to encrypt password
        let encrypted_password = Self::encrypt_password_hash(password, s_key)?;

        let web_access_url = format!("{}/drive/auth/login/access", self.api_base);
        internxt_log(&format!("[WEB AUTH] POST {}", web_access_url));

        let mut access_body = serde_json::json!({
            "email": email,
            "password": encrypted_password,
        });
        if !tfa.is_empty() {
            access_body["tfa"] = serde_json::Value::String(tfa.to_string());
        }

        let access_resp = self
            .client
            .post(&web_access_url)
            .header(CONTENT_TYPE, "application/json")
            .header("internxt-client", "aeroftp")
            .json(&access_body)
            .send()
            .await
            .inspect_err(|e| internxt_log(&format!("[WEB AUTH FAIL] Request error: {}", e)))
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!(
                    "{}, and the web login fallback could not be reached: {}",
                    plan_refused, e
                ))
            })?;

        let status = access_resp.status();
        internxt_log(&format!("[WEB AUTH] Response status: {}", status));

        if !status.is_success() {
            let retry_after = login_retry_after(&access_resp);
            let body = access_resp.text().await.unwrap_or_default();
            internxt_log(&format!(
                "[WEB AUTH FAIL] Body: {}",
                &body[..body.floor_char_boundary(200)]
            ));
            return Err(internxt_login_refused(
                &format!("{}, and the web login fallback failed", plan_refused),
                status,
                retry_after.as_deref(),
                &body,
            ));
        }

        let access_data: AccessResponse = access_resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!(
                "{}, and the web login fallback answered an unreadable response: {}",
                plan_refused, e
            ))
        })?;

        internxt_log(&format!(
            "[WEB AUTH OK] token_len={}",
            access_data.token.len()
        ));

        // Decrypt mnemonic
        let decrypted_mnemonic = Self::decrypt_text_with_key(&access_data.user.mnemonic, password)?;
        let word_count = decrypted_mnemonic.split_whitespace().count();
        if word_count != 12 && word_count != 24 {
            return Err(ProviderError::AuthenticationFailed(format!(
                "Invalid mnemonic format (expected 12 or 24 words, got {})",
                word_count
            )));
        }

        internxt_log(&format!(
            "[WEB AUTH] Mnemonic decrypted OK ({} words)",
            word_count
        ));

        let token = if access_data.new_token.is_empty() {
            access_data.token.clone()
        } else {
            access_data.new_token.clone()
        };

        self.token = SecretString::from(token);
        self.mnemonic = SecretString::from(decrypted_mnemonic);
        self.bucket = access_data.user.bucket.clone();
        self.root_folder_id = access_data.user.root_folder_id.clone();
        self.current_folder_id = self.root_folder_id.clone();
        self.basic_auth =
            Self::compute_basic_auth(&access_data.user.bridge_user, &access_data.user.user_id);
        self.apply_access_user(&access_data.user);

        self.dir_cache_insert(
            "/".to_string(),
            DirInfo {
                uuid: self.root_folder_id.clone(),
            },
        );

        self.connected = true;
        internxt_log(&format!("[WEB AUTH] Connected! API: {}", self.api_base));

        // Navigate to initial path if specified
        if let Some(ref initial) = self.config.initial_path {
            // As given: a name may begin or end with a space.
            let initial = initial.to_string();
            if !initial.is_empty() && initial != "/" {
                let normalized = Self::normalize_path(&initial);
                internxt_log(&format!(
                    "[WEB AUTH] Navigating to initial path: {}",
                    normalized
                ));
                match self.resolve_folder_uuid(&normalized).await {
                    Ok(uuid) => {
                        self.current_path = normalized;
                        self.current_folder_id = uuid;
                    }
                    Err(e) => {
                        let _ = self.disconnect().await;
                        return Err(super::start_folder_error(&normalized, e));
                    }
                }
            }
        }

        Ok(())
    }
}

impl InternxtProvider {
    fn apply_access_user(&mut self, user: &AccessUser) {
        let stable_id = if user.uuid.trim().is_empty() {
            &user.user_id
        } else {
            &user.uuid
        };
        self.account_id = (!stable_id.trim().is_empty()).then(|| stable_id.clone());
    }
}

// ─── StorageProvider Implementation ────────────────────────────────────────

#[async_trait]
impl StorageProvider for InternxtProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Internxt
    }

    fn display_name(&self) -> String {
        "Internxt Drive".to_string()
    }

    fn account_email(&self) -> Option<String> {
        self.connected.then(|| self.config.email.clone())
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        let account_id = self
            .account_id
            .as_deref()
            .filter(|account_id| !account_id.trim().is_empty())?;
        self.connected
            .then(|| serde_json::json!(["internxt", account_id]).to_string())
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        let email = self.config.email.clone();
        // INT-023: use expose_secret() inline, avoid storing password in a plain String
        // TODO: integrate `zeroize` crate for any unavoidable intermediate Strings
        let tfa = self.config.two_factor_code.clone().unwrap_or_default();

        internxt_log(&format!("[CONNECT] email={}, api={}", email, self.api_base));

        // Step 1: POST /drive/auth/login with email → get sKey + TFA flag
        // (login endpoint uses gateway /drive/ prefix: see GATEWAY doc)
        let login_url = format!("{}/drive/auth/login", self.api_base);
        tracing::debug!(target: "internxt", "[STEP 1] POST {}", login_url);
        let login_body = serde_json::json!({ "email": email });
        let login_resp = self
            .client
            .post(&login_url)
            .header(CONTENT_TYPE, "application/json")
            .header("internxt-client", "aeroftp")
            .json(&login_body)
            .send()
            .await
            .inspect_err(|e| internxt_log(&format!("[STEP 1 FAIL] Request error: {}", e)))
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!(
                    "Internxt login could not be reached: {}",
                    e
                ))
            })?;

        let login_status = login_resp.status();
        tracing::debug!(target: "internxt", "[STEP 1] Response status: {}", login_status);

        if !login_status.is_success() {
            let retry_after = login_retry_after(&login_resp);
            let body = login_resp.text().await.unwrap_or_default();
            tracing::debug!(target: "internxt", "[STEP 1 FAIL] Body: {}", &body[..body.floor_char_boundary(200)]);
            return Err(internxt_login_refused(
                "Internxt login failed",
                login_status,
                retry_after.as_deref(),
                &body,
            ));
        }

        let login_data: LoginResponse = login_resp
            .json()
            .await
            .inspect_err(|e| internxt_log(&format!("[STEP 1 FAIL] JSON parse: {}", e)))
            .map_http_err(|e| {
                ProviderError::ServerError(format!(
                    "Internxt login answered an unreadable response: {}",
                    e
                ))
            })?;

        tracing::debug!(target: "internxt", "[STEP 1 OK] sKey length={}, tfa_required={}", login_data.s_key.len(), login_data.tfa);

        if login_data.tfa && tfa.is_empty() {
            return Err(ProviderError::AuthenticationFailed(
                "2FA code required for this account".to_string(),
            ));
        }

        // Step 2: Encrypt password hash (use expose_secret() inline)
        tracing::debug!(target: "internxt", "[STEP 2] Encrypting password with sKey...");
        let encrypted_password =
            Self::encrypt_password_hash(self.config.password.expose_secret(), &login_data.s_key)?;
        tracing::debug!(target: "internxt", "[STEP 2 OK] Encrypted password length={}", encrypted_password.len());

        // Step 3: POST /drive/auth/cli/login/access
        // (CLI access endpoint uses gateway /drive/ prefix: see GATEWAY doc)
        let access_url = format!("{}/drive/auth/cli/login/access", self.api_base);
        tracing::debug!(target: "internxt", "[STEP 3] POST {}", access_url);
        let mut access_body = serde_json::json!({
            "email": email,
            "password": encrypted_password,
        });
        if !tfa.is_empty() {
            access_body["tfa"] = serde_json::Value::String(tfa.clone());
        }

        let access_resp = self
            .client
            .post(&access_url)
            .header(CONTENT_TYPE, "application/json")
            .header("internxt-client", "aeroftp")
            .json(&access_body)
            .send()
            .await
            .inspect_err(|e| internxt_log(&format!("[STEP 3 FAIL] Request error: {}", e)))
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!(
                    "Internxt CLI login could not be reached: {}",
                    e
                ))
            })?;

        let access_status = access_resp.status();
        tracing::debug!(target: "internxt", "[STEP 3] Response status: {}", access_status);

        if !access_status.is_success() {
            let retry_after = login_retry_after(&access_resp);
            let body = access_resp.text().await.unwrap_or_default();
            tracing::debug!(target: "internxt", "[STEP 3 FAIL] Body: {}", &body[..body.floor_char_boundary(200)]);

            // Check if this is the 402 free-tier block
            if access_status.as_u16() == 402 {
                internxt_log("[STEP 3] 402 = Free account blocked from CLI access. Trying web auth fallback...");

                // Try the web login on the gateway: /drive/auth/login/access
                let password_clone = self.config.password.expose_secret().to_string();
                let cli_refusal = super::sanitize_api_error(&body);
                let result = self
                    .connect_web_auth(
                        &email,
                        &password_clone,
                        &tfa,
                        &login_data.s_key,
                        &cli_refusal,
                    )
                    .await;
                // password_clone is a plain String on the stack; it will be dropped here.
                // SecretString's zeroize-on-drop still protects the original.
                return result;
            }

            return Err(internxt_login_refused(
                "Internxt CLI login failed",
                access_status,
                retry_after.as_deref(),
                &body,
            ));
        }

        let access_data: AccessResponse = access_resp
            .json()
            .await
            .inspect_err(|e| internxt_log(&format!("[STEP 3 FAIL] JSON parse: {}", e)))
            .map_http_err(|e| {
                ProviderError::ServerError(format!(
                    "Internxt CLI login answered an unreadable response: {}",
                    e
                ))
            })?;

        tracing::debug!(target: "internxt", "[STEP 3 OK] token_len={}", access_data.token.len());

        // Step 4: Decrypt mnemonic with user's password (expose_secret() inline)
        let decrypted_mnemonic = Self::decrypt_text_with_key(
            &access_data.user.mnemonic,
            self.config.password.expose_secret(),
        )?;

        // Validate BIP39 mnemonic (basic word count check)
        let word_count = decrypted_mnemonic.split_whitespace().count();
        if word_count != 12 && word_count != 24 {
            return Err(ProviderError::AuthenticationFailed(format!(
                "Invalid mnemonic format (expected 12 or 24 words, got {})",
                word_count
            )));
        }

        // Store auth state
        let token = if access_data.new_token.is_empty() {
            access_data.token.clone()
        } else {
            access_data.new_token.clone()
        };

        self.token = SecretString::from(token);
        self.mnemonic = SecretString::from(decrypted_mnemonic);
        self.bucket = access_data.user.bucket.clone();
        self.root_folder_id = access_data.user.root_folder_id.clone();
        self.current_folder_id = self.root_folder_id.clone();
        self.basic_auth =
            Self::compute_basic_auth(&access_data.user.bridge_user, &access_data.user.user_id);
        self.apply_access_user(&access_data.user);

        // Cache root
        self.dir_cache_insert(
            "/".to_string(),
            DirInfo {
                uuid: self.root_folder_id.clone(),
            },
        );

        self.connected = true;
        internxt_log(&format!(
            "Connected! Root folder: {}, Bucket: {}",
            self.root_folder_id, self.bucket
        ));

        // Navigate to initial path if specified
        if let Some(ref initial) = self.config.initial_path {
            // As given: a name may begin or end with a space.
            let initial = initial.to_string();
            if !initial.is_empty() && initial != "/" {
                let normalized = Self::normalize_path(&initial);
                internxt_log(&format!(
                    "[CONNECT] Navigating to initial path: {}",
                    normalized
                ));
                match self.resolve_folder_uuid(&normalized).await {
                    Ok(uuid) => {
                        self.current_path = normalized;
                        self.current_folder_id = uuid;
                    }
                    Err(e) => {
                        let _ = self.disconnect().await;
                        return Err(super::start_folder_error(&normalized, e));
                    }
                }
            }
        }

        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.account_id = None;
        // SecretString: replace with empty, old value is zeroized on drop
        self.token = SecretString::from(String::new());
        self.mnemonic = SecretString::from(String::new());
        self.bucket.clear();
        self.basic_auth.clear();
        self.root_folder_id.clear();
        self.current_folder_id.clear();
        self.current_path = "/".to_string();
        self.api_base = GATEWAY.to_string();
        self.dir_cache.clear();
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let resolved = self.resolve_path(path);
        let folder_uuid = self.resolve_folder_uuid(&resolved).await?;
        let cache_children = self.is_cached_exactly(&resolved);

        internxt_log(&format!(
            "[LIST] path={} uuid={} api_base={}",
            resolved, folder_uuid, self.api_base
        ));

        let mut entries = Vec::new();

        // List all folders, every page
        let mut trail = CursorTrail::default();
        let mut cursor: Option<String> = None;
        loop {
            let (folders, next) = self
                .content_page::<InternxtFolder>(&folder_uuid, "folders", cursor.as_deref())
                .await?;

            for folder in folders {
                let name = folder
                    .plain_name
                    .or(folder.name)
                    .unwrap_or_else(|| "unnamed".to_string());

                // Skip deleted/trashed
                if folder.status.as_deref() == Some("TRASHED")
                    || folder.status.as_deref() == Some("DELETED")
                {
                    continue;
                }

                // Cache this folder
                let folder_path = if resolved == "/" {
                    format!("/{}", name)
                } else {
                    format!("{}/{}", resolved, name)
                };
                let folder_path_clone = folder_path.clone();
                if cache_children {
                    self.dir_cache_insert(
                        folder_path,
                        DirInfo {
                            uuid: folder.uuid.clone(),
                        },
                    );
                }

                entries.push(RemoteEntry {
                    name: name.clone(),
                    path: folder_path_clone,
                    is_dir: true,
                    size: 0,
                    modified: folder.updated_at.clone(),
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: Default::default(),
                });
            }

            match trail.follow("folders", next)? {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }

        // List all files, every page
        let mut trail = CursorTrail::default();
        let mut cursor: Option<String> = None;
        loop {
            let (files, next) = self
                .content_page::<InternxtFile>(&folder_uuid, "files", cursor.as_deref())
                .await?;

            for file in files {
                // Skip deleted/trashed
                if file.status.as_deref() == Some("TRASHED")
                    || file.status.as_deref() == Some("DELETED")
                {
                    continue;
                }

                let name = Self::get_filename(&file);
                let size = Self::extract_size(&file.size);
                let mod_time = file
                    .modification_time
                    .clone()
                    .or_else(|| file.updated_at.clone());
                let file_path = if resolved == "/" {
                    format!("/{}", name)
                } else {
                    format!("{}/{}", resolved, name)
                };

                entries.push(RemoteEntry {
                    name,
                    path: file_path,
                    is_dir: false,
                    size,
                    modified: mod_time,
                    permissions: None,
                    owner: None,
                    group: None,
                    is_symlink: false,
                    link_target: None,
                    mime_type: None,
                    metadata: Default::default(),
                });
            }

            match trail.follow("files", next)? {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }

        internxt_log(&format!(
            "[LIST] Total entries: {} (path: {})",
            entries.len(),
            resolved
        ));
        Ok(entries)
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let uuid = self.resolve_folder_uuid(&resolved).await?;
        self.current_path = resolved;
        self.current_folder_id = uuid;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        self.cd("..").await
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_path = parent_path.to_string();
        let filename = filename.to_string();
        let parent_uuid = self.resolve_folder_uuid(&parent_path).await?;

        let file_info = self
            .find_file_in_folder(&parent_uuid, &filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(resolved.to_string()))?;
        let (file_uuid, file_id, file_bucket) = file_info;

        internxt_log(&format!(
            "Downloading {} (uuid: {}, fileId: {})",
            filename, file_uuid, file_id
        ));

        // Get bucket file info (shards + encryption index)
        let info_url = format!("/buckets/{}/files/{}/info", file_bucket, file_id);
        let info_resp = self
            .send_with_reauth(|this| {
                this.network_request(reqwest::Method::GET, &info_url)
                    .header("x-api-version", "2")
            })
            .await?;

        if !info_resp.status().is_success() {
            let status = info_resp.status();
            let body = info_resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Get file info failed ({}): {}",
                status,
                super::sanitize_api_error(&body)
            )));
        }

        let bucket_info: BucketFileInfo = info_resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse file info: {}", e))
        })?;

        // Handle empty files: atomic write for consistency
        if bucket_info.size == 0 {
            let atomic = super::atomic_write::AtomicFile::new(local_path)
                .await
                .map_err(|e| ProviderError::Other(format!("Failed to create file: {}", e)))?;
            atomic
                .commit()
                .await
                .map_err(|e| ProviderError::Other(format!("Failed to finalize download: {}", e)))?;
            return Ok(());
        }

        if bucket_info.shards.is_empty() {
            return Err(ProviderError::ServerError(
                "No shards found for file".to_string(),
            ));
        }

        // Derive encryption key from mnemonic + bucket + index
        let (key, iv) = Self::generate_file_key(
            self.mnemonic.expose_secret(),
            &file_bucket,
            &bucket_info.index,
        )?;

        // A file stored in several parts cannot be put together yet: the first
        // one alone would pass for the whole file.
        let [shard] = bucket_info.shards.as_slice() else {
            return Err(ProviderError::NotSupported(format!(
                "{filename} is stored in {} parts on Internxt, and AeroFTP can only download files stored in one",
                bucket_info.shards.len()
            )));
        };
        let dl_resp = self.send_retryable(self.client.get(&shard.url)).await?;

        if !dl_resp.status().is_success() {
            return Err(ProviderError::ServerError(format!(
                "Shard download failed: {}",
                dl_resp.status()
            )));
        }

        let total_size = dl_resp.content_length().unwrap_or(bucket_info.size as u64);
        let encrypted_data = dl_resp.bytes().await.map_http_err(|e| {
            ProviderError::Other(format!("Failed to read download stream: {}", e))
        })?;

        if let Some(ref progress) = on_progress {
            progress(encrypted_data.len() as u64, total_size);
        }

        // Decrypt
        let decrypted = Self::decrypt_file_content(&encrypted_data, &key, &iv)?;
        if decrypted.len() as i64 != bucket_info.size {
            return Err(ProviderError::TransferFailed(format!(
                "Internxt sent {} bytes of {filename}, which holds {}: nothing was written",
                decrypted.len(),
                bucket_info.size
            )));
        }

        // Write to file atomically
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Failed to create output file: {}", e)))?;
        atomic
            .write_all(&decrypted)
            .await
            .map_err(|e| ProviderError::Other(format!("Failed to write file: {}", e)))?;
        atomic
            .commit()
            .await
            .map_err(|e| ProviderError::Other(format!("Failed to finalize download: {}", e)))?;

        internxt_log(&format!(
            "Downloaded {} ({} bytes)",
            filename,
            decrypted.len()
        ));
        Ok(())
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        let staging = plaintext_staging_dir()?;
        let tmp = staging.path().join("download");
        let read = self.read_staged_download(remote_path, &tmp).await;
        // Every handle on the staged file is closed by now. `TempDir`'s drop
        // ignores removal errors, so close it explicitly and surface them.
        finish_staged_read(read, staging.close())
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_path = parent_path.to_string();
        let filename = filename.to_string();
        let parent_uuid = self.resolve_folder_uuid_exact(&parent_path).await?;

        // M9: Full file read into memory for client-side AES-256-CTR encryption before upload.
        // Internxt requires encrypted content + HMAC, which needs buffering the entire plaintext.
        // Practical limit: available RAM. For files >1GB, memory pressure may be significant.
        let data = tokio::fs::read(local_path)
            .await
            .map_err(|e| ProviderError::Other(format!("Failed to read file: {}", e)))?;
        let plain_size = data.len() as i64;

        internxt_log(&format!(
            "Uploading {} ({} bytes) to {}",
            filename, plain_size, resolved
        ));

        // The published replace API conditions only on UUID/user, not the
        // expected name or parent. A concurrent rename could make it replace
        // a moved file. Refuse before allocation; no delete/create fallback.
        if self
            .find_exact_file_in_folder(&parent_uuid, &filename)
            .await?
            .is_some()
        {
            return Err(ProviderError::AlreadyExists(
                "Internxt cannot safely overwrite an existing name without conditional replacement; the original was kept".into(),
            ));
        }

        if plain_size == 0 {
            let (name, ext) = Self::split_name_ext(&filename);
            self.create_file_meta(None, &parent_uuid, &name, &ext, 0)
                .await
                .map_err(Self::annotate_stored_create_meta)?;
            return Ok(());
        }

        // Generate random encryption index
        let mut index_bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut index_bytes);
        let enc_index = hex::encode(index_bytes);

        // Derive per-file key
        let (key, iv) =
            Self::generate_file_key(self.mnemonic.expose_secret(), &self.bucket, &enc_index)?;

        // Encrypt
        let encrypted = bytes::Bytes::from(Self::encrypt_file_content(&data, &key, &iv)?);

        // The encrypted body reports its bytes as they go out, counted
        // against the file; 100 percent waits until Internxt has registered
        // the file (see `UploadProgress`).
        let progress = super::upload_progress::UploadProgress::encoded(
            on_progress,
            data.len() as u64,
            encrypted.len() as u64,
        );
        progress.start();

        // Single-shard upload supports files up to ~5GB on current Internxt plans.
        // For larger files, multi-shard upload with multiparts=N would be needed.
        // TODO: Multi-shard upload for files exceeding single-shard limit
        let start_url = format!("/v2/buckets/{}/files/start?multiparts=1", self.bucket);
        let start_body = serde_json::json!({
            "uploads": [{ "index": 0, "size": plain_size }]
        });

        let full_start_url = format!("{}/network{}", GATEWAY, start_url);
        internxt_log(&format!(
            "[UPLOAD] POST {} (size={})",
            full_start_url, plain_size
        ));

        // A failed response can follow a committed session allocation. Only
        // explicit refusals may be retried by the transport/auth layers.
        let start_data = self
            .start_upload_session(|this| {
                this.network_request(reqwest::Method::POST, &start_url)
                    .header(CONTENT_TYPE, "application/json; charset=utf-8")
                    .json(&start_body)
            })
            .await?;

        if start_data.uploads.is_empty() {
            return Err(ProviderError::ServerError(
                "No upload parts returned".to_string(),
            ));
        }

        let part = &start_data.uploads[0];
        let upload_url = if !part.urls.is_empty() {
            part.urls[0].clone()
        } else {
            part.url.clone().unwrap_or_default()
        };

        if upload_url.is_empty() {
            return Err(ProviderError::ServerError(
                "No upload URL provided".to_string(),
            ));
        }

        // Transfer encrypted data. The body is built again for every
        // attempt, from the same `Bytes`.
        let transfer_resp = send_with_retry_replayable(
            &self.client,
            || {
                self.client
                    .put(&upload_url)
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .body(progress.bytes_body(encrypted.clone()))
            },
            &self.retry_config,
        )
        .await
        .map_http_err(|e| ProviderError::ConnectionFailed(format!("Request failed: {}", e)))?;

        if !transfer_resp.status().is_success() {
            let status = transfer_resp.status();
            let body = transfer_resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Upload transfer failed ({}): {}",
                status,
                super::sanitize_api_error(&body)
            )));
        }

        // RIPEMD-160(SHA-256(encrypted_data)): matches the Internxt web client and rclone adapter.
        // The API field is labeled "sha256_of_encrypted_data" but the actual hash algorithm
        // is RIPEMD-160 wrapping SHA-256, a Bitcoin-style hash (Hash160) used by Internxt's
        // Bridge service for shard integrity verification.
        let sha256_result = Sha256::digest(&encrypted);
        let ripemd_hash = hex::encode(Ripemd160::digest(sha256_result));

        // Finish upload
        let finish_url = format!("/v2/buckets/{}/files/finish", self.bucket);
        let finish_body = serde_json::json!({
            "index": enc_index,
            "shards": [{ "hash": ripemd_hash, "uuid": part.uuid }]
        });

        let finish_resp = self
            .send_with_reauth(|this| {
                this.network_request(reqwest::Method::POST, &finish_url)
                    .header(CONTENT_TYPE, "application/json; charset=utf-8")
                    .json(&finish_body)
            })
            .await?;

        if !finish_resp.status().is_success() {
            let status = finish_resp.status();
            let body = finish_resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Finish upload failed ({}): {}",
                status,
                super::sanitize_api_error(&body)
            )));
        }

        let finish_data: FinishUploadResp = finish_resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse finish upload: {}", e))
        })?;

        if finish_data.id.trim().is_empty() {
            return Err(ProviderError::ParseError(
                "Internxt upload finish returned no content ID; original kept".into(),
            ));
        }
        let (name, ext) = Self::split_name_ext(&filename);
        super::copy_stop::finish_anyway(self.create_file_meta(
            Some(&finish_data.id),
            &parent_uuid,
            &name,
            &ext,
            plain_size,
        ))
        .await
        .map_err(Self::annotate_stored_create_meta)?;

        progress.complete();
        internxt_log(&format!("Uploaded {} OK", filename));
        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let (parent_path, folder_name) = Self::split_path(&resolved);
        let parent_path = parent_path.to_string();
        let folder_name = folder_name.to_string();
        let parent_uuid = self.resolve_folder_uuid(&parent_path).await?;
        let cache_new = self.is_cached_exactly(&parent_path);

        internxt_log(&format!(
            "Creating folder: {} in {}",
            folder_name, parent_path
        ));

        let now = chrono::Utc::now().to_rfc3339();
        let body = serde_json::json!({
            "plainName": folder_name,
            "parentFolderUuid": parent_uuid,
            "creationTime": now,
            "modificationTime": now,
        });

        let resp = self
            .send_with_reauth(|this| {
                this.drive_request(reqwest::Method::POST, "/folders")
                    .header(CONTENT_TYPE, "application/json")
                    .json(&body)
            })
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Create folder failed ({}): {}",
                status,
                super::sanitize_api_error(&body)
            )));
        }

        let folder_data: CreateFolderResponse = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse create folder response: {}", e))
        })?;

        // Cache new folder, when its parent was resolved exactly.
        if cache_new {
            self.dir_cache_insert(
                resolved,
                DirInfo {
                    uuid: folder_data.uuid,
                },
            );
        }

        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let (parent_path, filename) = Self::split_path(&resolved);
        let parent_path = parent_path.to_string();
        let filename = filename.to_string();
        let parent_uuid = self.resolve_folder_uuid_exact(&parent_path).await?;

        let file_info = self
            .find_exact_file_in_folder(&parent_uuid, &filename)
            .await?
            .ok_or_else(|| ProviderError::NotFound(resolved.to_string()))?;

        self.delete_file_by_uuid(&file_info.0).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        self.refuse_non_empty_dir(path).await?;
        let resolved = self.resolve_path(path);
        let uuid = self.resolve_folder_uuid_exact(&resolved).await?;
        self.delete_folder_by_uuid(&uuid, &resolved).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        // The folder by its exact path, and then everything in it by the
        // uuids of its listings, never by path again.
        let uuid = self.resolve_folder_uuid_exact(&resolved).await?;
        // The folders above it, which the delete must never reach: resolving
        // the folder resolved each of them, so this asks the cache.
        let mut met = HashSet::from([self.root_folder_id.clone()]);
        let mut above = resolved.trim_end_matches('/');
        while let Some((parent, _)) = above.rsplit_once('/') {
            above = parent;
            if parent.is_empty() {
                break;
            }
            met.insert(self.resolve_folder_uuid_exact(parent).await?);
        }
        self.remove_folder_tree(&uuid, &resolved, &mut met).await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // Internxt: DELETE /storage/trash with body { items: [{ uuid, type }] }.
        // Use the existing list_trash to recover uuid + type by basename.
        // The uuid is encoded in the synthetic path "[Trash]/{uuid}" set by
        // list_trash; is_dir distinguishes file vs folder for the API "type".
        //
        // Empirical note: on the gateway tested (gateway.internxt.com,
        // 2026-05-09) `DELETE /drive/files/{uuid}` already removes the file
        // hard (the trash listing remains empty after the call) so this
        // override mostly returns Ok(false). It is wired anyway because
        // other Internxt deployments and workspace plans do route through
        // a recoverable trash, in which case the name match + DELETE
        // /storage/trash flow works correctly.
        //
        // The match is by exact name among the items trashed from the
        // path's folder (resolved by exact names): by name alone, a purge of
        // `/new/a.txt` could take a trashed `/old/a.txt`. Ok(false) when
        // the folder is no longer there to tell which item is this path;
        // refused when several items of that name were trashed from it.
        let resolved = self.resolve_path(path);
        let (parent_path, basename) = Self::split_path(&resolved);
        let (parent_path, basename) = (parent_path.to_string(), basename.to_string());
        if basename.is_empty() {
            return Ok(false);
        }
        let parent_uuid = match self.resolve_folder_uuid_exact(&parent_path).await {
            Ok(uuid) => uuid,
            Err(ProviderError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let trashed = self.list_trash().await?;
        let from_parent = |e: &&RemoteEntry| e.metadata.get("parent_uuid") == Some(&parent_uuid);
        let matches: Vec<(String, bool)> = trashed
            .iter()
            .filter(from_parent)
            .filter(|e| e.name == basename)
            .filter_map(|e| {
                let uuid = e.path.strip_prefix("[Trash]/")?.to_string();
                if uuid.is_empty() {
                    None
                } else {
                    Some((uuid, e.is_dir))
                }
            })
            .collect();
        let (uuid, is_dir) = match super::the_one_trashed_item(path, matches)? {
            Some(t) => t,
            None => return Ok(false),
        };
        let kind = if is_dir { "folder" } else { "file" };
        let payload = serde_json::json!({
            "items": [{ "uuid": uuid, "type": kind }]
        });
        let resp = self
            .send_with_reauth(|this| {
                this.drive_request(reqwest::Method::DELETE, "/storage/trash")
                    .json(&payload)
            })
            .await?;
        let status = resp.status();
        if !status.is_success() && status.as_u16() != 204 {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Permanent trash delete failed ({}): {}",
                status,
                super::sanitize_api_error(&body)
            )));
        }
        Ok(true)
    }

    /// A move to the new folder, which keeps the name, and a rename in
    /// place, as needed. Internxt refuses a taken name (409), but at the
    /// second step the first had already happened, so the destination is
    /// looked up first and a taken one refused before any change. When the
    /// destination folder already holds the old name the rename goes first,
    /// in the source folder; if the second step fails the first is undone.
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let from_resolved = self.resolve_path(from);
        let to_resolved = self.resolve_path(to);
        if from_resolved == to_resolved {
            return Ok(());
        }
        super::refuse_occupied_destination(self, &from_resolved, &to_resolved).await?;
        let (from_parent, from_name) = Self::split_path(&from_resolved);
        let (from_parent, from_name) = (from_parent.to_string(), from_name.to_string());
        let (to_parent, to_name) = Self::split_path(&to_resolved);
        let (to_parent, to_name) = (to_parent.to_string(), to_name.to_string());
        let join = |parent: &str, name: &str| format!("{}/{name}", parent.trim_end_matches('/'));
        let from_parent_uuid = self.resolve_folder_uuid(&from_parent).await?;

        let (kind, uuid) = match self
            .find_file_in_folder(&from_parent_uuid, &from_name)
            .await?
        {
            Some((file_uuid, _, _)) => ("files", file_uuid),
            None => match self.resolve_folder_uuid(&from_resolved).await {
                Ok(folder_uuid) => ("folders", folder_uuid),
                Err(ProviderError::NotFound(_)) => {
                    return Err(ProviderError::NotFound(from_resolved.to_string()))
                }
                Err(e) => return Err(e),
            },
        };

        let renames = from_name != to_name;
        let outcome: Result<(), ProviderError> = async {
            if from_parent == to_parent {
                if renames {
                    self.rename_item(kind, &uuid, &to_name, &to_resolved)
                        .await?;
                }
            } else {
                let to_parent_uuid = self.resolve_folder_uuid(&to_parent).await?;
                let moved_to = join(&to_parent, &from_name);
                let rename_first = renames && self.exists(&moved_to).await?;
                if rename_first {
                    let renamed_at = join(&from_parent, &to_name);
                    if self.exists(&renamed_at).await? {
                        return Err(ProviderError::Other(format!(
                            "Cannot move {from_resolved} to {to_resolved} in two steps without two \
                             items sharing a name: {moved_to} and {renamed_at} both exist"
                        )));
                    }
                    self.rename_item(kind, &uuid, &to_name, &renamed_at).await?;
                    if let Err(e) = self
                        .move_item(kind, &uuid, &to_parent_uuid, &to_resolved)
                        .await
                    {
                        let undone = self
                            .rename_item(kind, &uuid, &from_name, &from_resolved)
                            .await;
                        return Err(super::second_step_failed(
                            &from_resolved,
                            &to_resolved,
                            &renamed_at,
                            e,
                            undone,
                        ));
                    }
                } else {
                    self.move_item(kind, &uuid, &to_parent_uuid, &moved_to)
                        .await?;
                    if renames {
                        if let Err(e) = self.rename_item(kind, &uuid, &to_name, &to_resolved).await
                        {
                            let undone = self
                                .move_item(kind, &uuid, &from_parent_uuid, &from_resolved)
                                .await;
                            return Err(super::second_step_failed(
                                &from_resolved,
                                &to_resolved,
                                &moved_to,
                                e,
                                undone,
                            ));
                        }
                    }
                }
            }
            Ok(())
        }
        .await;

        // Whatever happened, the ids cached for either path, and for
        // everything under them, may now point at a moved folder. Under every
        // capitalization, as in `rmdir`.
        super::forget_cached_subtree_ignoring_case(&mut self.dir_cache, &from_resolved);
        super::forget_cached_subtree_ignoring_case(&mut self.dir_cache, &to_resolved);
        if outcome.is_ok() && kind == "folders" && self.is_cached_exactly(&to_parent) {
            self.dir_cache_insert(to_resolved, DirInfo { uuid });
        }
        outcome
    }

    /// No: Internxt refuses a taken name (409) and has no overwrite on
    /// rename or move, so there is no one-step replace, and the callers that
    /// need one refuse before they write anything.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let resolved = self.resolve_path(path);
        let (parent_path, name) = Self::split_path(&resolved);
        let parent_path = parent_path.to_string();
        let name = name.to_string();
        let parent_uuid = self.resolve_folder_uuid(&parent_path).await?;

        // Try as file
        if let Some((_, _, _)) = self.find_file_in_folder(&parent_uuid, &name).await? {
            // Re-list to get full entry info
            let entries = self.list(&parent_path).await?;
            for entry in entries {
                if entry.name == name {
                    return Ok(entry);
                }
            }
        }

        // Try as folder. Only an absence is NotFound: a refused lookup says
        // nothing about the path, and read as absent it made the look before
        // a rename report a taken name as free.
        match self.resolve_folder_uuid(&resolved).await {
            Ok(_) => {}
            Err(ProviderError::NotFound(_)) => {
                return Err(ProviderError::NotFound(resolved.to_string()))
            }
            Err(e) => return Err(e),
        }
        Ok(RemoteEntry {
            name: name.to_string(),
            path: resolved.clone(),
            is_dir: true,
            size: 0,
            modified: None,
            permissions: None,
            owner: None,
            group: None,
            is_symlink: false,
            link_target: None,
            mime_type: None,
            metadata: Default::default(),
        })
    }

    async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
        let entry = self.stat(path).await?;
        Ok(entry.size)
    }

    async fn exists(&mut self, path: &str) -> Result<bool, ProviderError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn keep_alive(&mut self) -> Result<(), ProviderError> {
        if let Err(e) = self.refresh_token_once().await {
            tracing::debug!(target: "internxt", "Token refresh failed: {}, token may still be valid", e);
        }
        Ok(())
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok(format!("Internxt Drive ({})", self.config.email))
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        // GET /drive/users/usage
        let usage_resp = self
            .send_with_reauth(|this| this.drive_request(reqwest::Method::GET, "/users/usage"))
            .await?;

        let used = if usage_resp.status().is_success() {
            let data: UsageResponse = usage_resp.json().await.unwrap_or(UsageResponse {
                drive: None,
                total: None,
            });
            data.total.or(data.drive).unwrap_or(0) as u64
        } else {
            0
        };

        // GET /drive/users/limit
        let limit_resp = self
            .send_with_reauth(|this| this.drive_request(reqwest::Method::GET, "/users/limit"))
            .await?;

        let total = if limit_resp.status().is_success() {
            let data: LimitResponse = limit_resp
                .json()
                .await
                .unwrap_or(LimitResponse { max_space_bytes: 0 });
            data.max_space_bytes as u64
        } else {
            0
        };

        Ok(StorageInfo {
            used,
            total,
            free: total.saturating_sub(used),
            versioning_bytes: None,
        })
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        // Shaped-graph multipart trait (S3-T07): intentionally NotSupported
        // by design.
        //
        // Internxt's storage layer is built on Storj-style erasure coding:
        // every file is split client-side into k-of-n shards and each
        // shard is uploaded to a different farmer node bridge. The
        // multipart trait's `upload_part` contract (independent
        // append-able byte slices with a deterministic byte offset)
        // does not map onto sharding - parts and shards are not the
        // same thing, and pretending otherwise would corrupt the
        // erasure-coding metadata.
        //
        // A wrapper that buffered shards in memory and pretended each
        // shard was a `upload_part` would defeat both the bandwidth
        // budget (parallel sharding is the whole point of the protocol)
        // and the streaming property the legacy upload() relies on.
        //
        // The legacy `upload()` already streams + shards correctly, so
        // the runner picks that path for every file on this backend.
        super::TransferOptimizationHints {
            supports_resume_download: true,
            ..Default::default()
        }
    }
}

// ─── Helper methods (not part of trait) ────────────────────────────────────

impl InternxtProvider {
    /// Download into the staging path and read it back, within the size cap.
    async fn read_staged_download(
        &mut self,
        remote_path: &str,
        tmp: &std::path::Path,
    ) -> Result<Vec<u8>, ProviderError> {
        let tmp_str = tmp.to_string_lossy().to_string();
        self.download(remote_path, &tmp_str, None).await?;

        // H2: Check file size before reading to prevent OOM
        let limit = super::MAX_DOWNLOAD_TO_BYTES;
        let metadata = tokio::fs::metadata(tmp)
            .await
            .map_err(|e| ProviderError::Other(format!("Failed to stat temp file: {}", e)))?;
        if metadata.len() > limit {
            return Err(ProviderError::TransferFailed(format!(
                "File too large for in-memory download ({:.1} MB). Use streaming download for files over {:.0} MB.",
                metadata.len() as f64 / 1_048_576.0,
                limit as f64 / 1_048_576.0,
            )));
        }

        tokio::fs::read(tmp)
            .await
            .map_err(|e| ProviderError::Other(format!("Failed to read temp file: {}", e)))
    }

    /// Split "document.pdf" → ("document", "pdf"), "README" → ("README", "")
    fn split_name_ext(filename: &str) -> (String, String) {
        match filename.rfind('.') {
            Some(pos) if pos > 0 => (filename[..pos].to_string(), filename[pos + 1..].to_string()),
            _ => (filename.to_string(), String::new()),
        }
    }

    /// The content is already stored. A 5xx, a timeout, or a success body
    /// that cannot be read, does not prove the name is absent. A 4xx stays
    /// unchanged.
    fn annotate_stored_create_meta(error: ProviderError) -> ProviderError {
        if matches!(error, ProviderError::Timeout) {
            return ProviderError::ServerError(
                "It may have completed. Check remote state before retrying.".into(),
            );
        }
        let ProviderError::ServerError(message) = error else {
            return error;
        };
        let uncertain = message.starts_with("Failed to parse create file meta response:")
            || Self::create_meta_status_is_server_error(&message);
        if !uncertain {
            return ProviderError::ServerError(message);
        }
        ProviderError::ServerError(format!(
            "{message}. It may have completed. Check remote state before retrying."
        ))
    }

    fn create_meta_status_is_server_error(message: &str) -> bool {
        let Some(rest) = message.strip_prefix("Create file meta failed (") else {
            return false;
        };
        let Some(code) = rest.split(|c: char| !c.is_ascii_digit()).next() else {
            return false;
        };
        matches!(code.parse::<u16>(), Ok(status) if (500..600).contains(&status))
    }

    /// Create file metadata in Drive after network upload
    async fn create_file_meta(
        &mut self,
        file_id: Option<&str>,
        folder_uuid: &str,
        plain_name: &str,
        file_type: &str,
        size: i64,
    ) -> Result<CreateMetaResponse, ProviderError> {
        let now = chrono::Utc::now().to_rfc3339();

        let mut body = serde_json::json!({
            "name": plain_name,
            "bucket": self.bucket,
            "encryptVersion": "03-aes",
            "folderUuid": folder_uuid,
            "size": size,
            "plainName": plain_name,
            "type": file_type,
            "creationTime": now,
            "date": now,
            "modificationTime": now,
        });

        if let Some(id) = file_id {
            body["fileId"] = serde_json::Value::String(id.to_string());
        }

        let resp = self
            .send_create_meta(|this| {
                this.drive_request(reqwest::Method::POST, "/files")
                    .header(CONTENT_TYPE, "application/json; charset=utf-8")
                    .json(&body)
            })
            .await?;

        if resp.status() == reqwest::StatusCode::CONFLICT {
            let filename = if file_type.is_empty() {
                plain_name.to_string()
            } else {
                format!("{plain_name}.{file_type}")
            };
            return Err(ProviderError::AlreadyExists(filename));
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let resp_body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Create file meta failed ({}): {}",
                status,
                super::sanitize_api_error(&resp_body)
            )));
        }

        resp.json::<CreateMetaResponse>().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to parse create file meta response: {}", e))
        })
    }

    /// Build and send an HTTP request with retry on 429/5xx.
    /// Accepts a RequestBuilder (from drive_request/network_request + chained modifiers),
    /// builds the final Request, and sends it through the shared http_retry module.
    async fn send_retryable(
        &self,
        rb: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ProviderError> {
        self.send_with_policy(rb, &self.retry_config).await
    }

    async fn send_with_policy(
        &self,
        rb: reqwest::RequestBuilder,
        config: &HttpRetryConfig,
    ) -> Result<reqwest::Response, ProviderError> {
        let request = rb
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, config)
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("Request failed: {}", e)))
    }

    async fn send_auth_checked(
        &self,
        rb: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ProviderError> {
        let resp = self.send_retryable(rb).await?;
        if resp.status().as_u16() == 401 {
            let body = resp.text().await.unwrap_or_default();
            return Err(internxt_auth_failure(
                "Internxt token expired or invalid",
                &super::sanitize_api_error(&body),
            ));
        }
        Ok(resp)
    }

    async fn with_reauth<T, F>(&mut self, mut op: F) -> Result<T, ProviderError>
    where
        F: for<'a> FnMut(&'a mut Self) -> BoxFuture<'a, Result<T, ProviderError>>,
    {
        match op(self).await {
            Err(ProviderError::AuthenticationFailed(msg)) => {
                tracing::warn!(
                    target: "internxt",
                    "Authenticated Internxt request failed; refreshing credentials and retrying once: {}",
                    msg
                );
                self.reauth().await?;
                op(self).await
            }
            other => other,
        }
    }

    async fn send_with_reauth<F>(
        &mut self,
        mut build: F,
    ) -> Result<reqwest::Response, ProviderError>
    where
        F: FnMut(&Self) -> reqwest::RequestBuilder,
    {
        self.with_reauth(|this| {
            let rb = build(this);
            Box::pin(async move { this.send_auth_checked(rb).await })
        })
        .await
    }

    /// Create-meta is the publication. `is_connect` is a failure before the
    /// request is sent. Any other transport failure can follow bytes that
    /// already left, so it carries the uncertain-publish warning. Timeouts
    /// stay `ProviderError::Timeout` and are annotated by the caller.
    async fn send_create_meta<F>(
        &mut self,
        mut build: F,
    ) -> Result<reqwest::Response, ProviderError>
    where
        F: FnMut(&Self) -> reqwest::RequestBuilder,
    {
        self.with_reauth(|this| {
            let rb = build(this);
            Box::pin(async move {
                let request = rb.build().map_err(|e| {
                    ProviderError::ConnectionFailed(format!("Build request failed: {e}"))
                })?;
                let resp = send_with_retry(&this.client, request, &this.retry_config)
                    .await
                    .map_http_err(Self::map_create_meta_transport)?;
                if resp.status().as_u16() == 401 {
                    let body = resp.text().await.unwrap_or_default();
                    return Err(internxt_auth_failure(
                        "Internxt token expired or invalid",
                        &super::sanitize_api_error(&body),
                    ));
                }
                Ok(resp)
            })
        })
        .await
    }

    fn map_create_meta_transport(error: reqwest::Error) -> ProviderError {
        if error.is_connect() {
            return ProviderError::ConnectionFailed(format!("Request failed: {error}"));
        }
        ProviderError::ConnectionFailed(format!(
            "Request failed: {error}. It may have completed. Check remote state before retrying."
        ))
    }

    /// Allocate at most one session after an ambiguous response. A 5xx,
    /// truncated response or malformed JSON does not prove allocation failed.
    async fn start_upload_session<F>(&mut self, build: F) -> Result<StartUploadResp, ProviderError>
    where
        F: FnMut(&Self) -> reqwest::RequestBuilder,
    {
        let resp = self.send_with_reauth(build).await?;
        let status = resp.status();
        if !status.is_success() {
            if !status.is_server_error() {
                let body = resp.text().await.unwrap_or_default();
                return Err(ProviderError::ServerError(format!(
                    "Start upload failed ({status}): {}",
                    super::sanitize_api_error(&body)
                )));
            }
            return Err(ProviderError::ServerError(format!(
                "Start upload returned {status}; it may have completed. Check remote state before retrying."
            )));
        }
        resp.json::<StartUploadResp>().await.map_http_err(|_| {
            ProviderError::ServerError(
                "Could not read the allocated upload session; it may have completed. Check remote state before retrying.".into()
            )
        })
    }

    async fn refresh_token_once(&mut self) -> Result<(), ProviderError> {
        let resp = self
            // This GET rotates credentials, so it is not a read-only query.
            .send_with_policy(
                self.drive_request(reqwest::Method::GET, "/users/refresh"),
                &self.retry_config.clone().refused_only(),
            )
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(internxt_auth_failure(
                "Internxt token refresh failed",
                &format!("{}: {}", status, super::sanitize_api_error(&body)),
            ));
        }

        let body = resp.text().await.unwrap_or_default();
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
            if let Some(new_token) = parsed.get("newToken").and_then(|v| v.as_str()) {
                if !new_token.is_empty() {
                    self.token = SecretString::from(new_token.to_string());
                    tracing::debug!(target: "internxt", "Token refreshed successfully");
                }
            }
        }
        Ok(())
    }

    fn reauth(&mut self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            if self.refresh_token_once().await.is_ok() {
                return Ok(());
            }

            let previous_path = self.current_path.clone();
            tracing::info!(target: "internxt", "Falling back to fresh Internxt login after refresh failure");
            self.connect().await?;

            if previous_path != "/" {
                match Box::pin(self.resolve_folder_uuid(&previous_path)).await {
                    Ok(uuid) => {
                        self.current_path = previous_path;
                        self.current_folder_id = uuid;
                    }
                    Err(e) => {
                        tracing::debug!(
                            target: "internxt",
                            "Could not restore Internxt cwd after reauth: {}",
                            e
                        );
                    }
                }
            }
            Ok(())
        })
    }

    // TODO: Share links via POST /storage/share/{type}/{id}
    // TODO: Versioning via GET /files/{uuid}/versions
    // TODO: Workspace support (enterprise feature)
    // TODO: Search via POST /users/search or GET /fuzzy/{query}

    /// List trashed files and folders (paginated).
    /// Uses GET /drive/storage/trash/paginated.
    /// The endpoint requires both `type` (files|folders) and `root` (bool)
    /// query parameters: omitting either returns 400 Bad Request. So we
    /// page through `type=folders` and `type=files` separately and merge
    /// the results.
    #[allow(dead_code)]
    pub async fn list_trash(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        let mut results = Vec::new();

        // First pass: trashed folders.
        self.fetch_trash_page("folders", &mut results).await?;
        // Second pass: trashed files.
        self.fetch_trash_page("files", &mut results).await?;

        internxt_log(&format!("[TRASH] Listed {} trashed items", results.len()));
        Ok(results)
    }

    async fn fetch_trash_page(
        &mut self,
        kind: &str,
        out: &mut Vec<RemoteEntry>,
    ) -> Result<(), ProviderError> {
        let limit: usize = 50;
        let mut offset: usize = 0;
        loop {
            let url = format!(
                "/storage/trash/paginated?offset={}&limit={}&type={}&root=true",
                offset, limit, kind
            );
            let resp = self
                .send_with_reauth(|this| this.drive_request(reqwest::Method::GET, &url))
                .await?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(ProviderError::ServerError(format!(
                    "List trash failed ({}): {}",
                    status,
                    super::sanitize_api_error(&body)
                )));
            }

            let raw = resp.text().await.map_http_err(|e| {
                ProviderError::ServerError(format!("Failed to read trash response: {}", e))
            })?;
            let parsed: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
                ProviderError::ServerError(format!("Failed to parse trash response: {}", e))
            })?;

            // The Internxt API returns either { "result": [...] } (newer
            // shape) or a top-level array { "files": [...], "folders": [...] }
            // (older shape). Be lenient with both.
            let items = parsed
                .get("result")
                .and_then(|v| v.as_array())
                .or_else(|| parsed.get(kind).and_then(|v| v.as_array()))
                .cloned()
                .unwrap_or_default();

            let page_count = items.len();
            for item in items {
                let uuid = item
                    .get("uuid")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let updated = item
                    .get("updatedAt")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                // The folder the item was trashed from: `folderUuid` on a
                // file, `parentUuid` on a folder.
                let mut metadata = HashMap::new();
                if let Some(parent) = item
                    .get("folderUuid")
                    .or_else(|| item.get("parentUuid"))
                    .and_then(|v| v.as_str())
                {
                    metadata.insert("parent_uuid".to_string(), parent.to_string());
                }
                if kind == "folders" {
                    let name = item
                        .get("plainName")
                        .or_else(|| item.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("unnamed")
                        .to_string();
                    out.push(RemoteEntry {
                        name,
                        path: format!("[Trash]/{}", uuid),
                        is_dir: true,
                        size: 0,
                        modified: updated,
                        permissions: None,
                        owner: None,
                        group: None,
                        is_symlink: false,
                        link_target: None,
                        mime_type: None,
                        metadata,
                    });
                } else {
                    let plain_name = item
                        .get("plainName")
                        .or_else(|| item.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("unnamed");
                    let file_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let name = if file_type.is_empty() {
                        plain_name.to_string()
                    } else {
                        format!("{}.{}", plain_name, file_type)
                    };
                    let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                    out.push(RemoteEntry {
                        name,
                        path: format!("[Trash]/{}", uuid),
                        is_dir: false,
                        size,
                        modified: updated,
                        permissions: None,
                        owner: None,
                        group: None,
                        is_symlink: false,
                        link_target: None,
                        mime_type: None,
                        metadata,
                    });
                }
            }

            if page_count < limit {
                break;
            }
            offset += limit;
        }
        Ok(())
    }

    /// Whether this provider supports trash management
    #[allow(dead_code)]
    pub fn supports_trash(&self) -> bool {
        true
    }
}

/// The error of a refused move or rename step. Internxt answers a taken name
/// with 409: that is AlreadyExists (the CLI's exit 9), the one sync and
/// `mkdir -p` handle.
fn rename_refused(what: &str, status: reqwest::StatusCode, body: &str, to: &str) -> ProviderError {
    if status == reqwest::StatusCode::CONFLICT {
        return ProviderError::AlreadyExists(to.to_string());
    }
    ProviderError::ServerError(format!(
        "{what} failed ({}): {}",
        status,
        super::sanitize_api_error(body)
    ))
}

/// Private staging for decrypted bytes: a directory only the owner can enter
/// (`0o700` on Unix; `tempfile` would otherwise follow the umask), removed with
/// its contents when dropped, on success and on every error path.
fn plaintext_staging_dir() -> Result<tempfile::TempDir, ProviderError> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("aeroftp_internxt_");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
        .tempdir()
        .map_err(|e| ProviderError::Other(format!("Failed to create staging directory: {}", e)))
}

/// Outcome of a staged in-memory download once its directory is closed. A
/// cleanup failure is never silent: it fails an otherwise good read, because
/// decrypted bytes stayed on disk, and is logged when the read already failed.
fn finish_staged_read(
    read: Result<Vec<u8>, ProviderError>,
    cleanup: std::io::Result<()>,
) -> Result<Vec<u8>, ProviderError> {
    match (read, cleanup) {
        (read, Ok(())) => read,
        (Ok(_), Err(e)) => Err(ProviderError::Other(format!(
            "Failed to remove the staged download: {}",
            e
        ))),
        (Err(error), Err(e)) => {
            internxt_log(&format!("Failed to remove the staged download: {}", e));
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = test_provider();
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Internxt,
            "/opened",
            |path| provider.resolve_path(path),
        );
    }

    #[test]
    fn staged_read_never_hides_a_cleanup_failure() {
        let gone = || std::io::Error::other("busy");
        assert_eq!(finish_staged_read(Ok(vec![1]), Ok(())).unwrap(), vec![1]);
        let error = finish_staged_read(Ok(vec![1]), Err(gone())).unwrap_err();
        assert!(error.to_string().contains("staged download"), "{error}");
        let failed = || Err(ProviderError::TransferFailed("network".into()));
        for cleanup in [Ok(()), Err(gone())] {
            let error = finish_staged_read(failed(), cleanup).unwrap_err();
            assert!(error.to_string().contains("network"), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn plaintext_staging_is_owner_only_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        // The mode is explicit: under a typical 022 umask a default directory
        // would be 0755. The umask is process-global, so the test leaves it.
        let staging = plaintext_staging_dir().expect("staging directory");
        let path = staging.path().to_path_buf();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        std::fs::write(path.join("download"), b"decrypted").unwrap();
        drop(staging);
        assert!(
            !path.exists(),
            "staged plaintext is removed with its directory"
        );
    }

    use super::*;

    #[tokio::test]
    async fn an_upload_start_is_not_repeated_after_503_or_a_broken_success() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for status in [
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::http::StatusCode::OK,
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let app = axum::Router::new().route(
                "/start",
                axum::routing::post(move || {
                    seen.fetch_add(1, Ordering::SeqCst);
                    async move { (status, "broken response") }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/start", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = test_provider();
            let outcome = p
                .start_upload_session(|this| {
                    this.client
                        .post(&url)
                        .json(&serde_json::json!({"uploads":[{"index":0,"size":4}]}))
                })
                .await;
            server.abort();
            assert!(
                outcome.is_err(),
                "an uncertain create cannot be reported as success"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn a_refused_upload_start_reports_the_sanitized_reason() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for status in [400, 402, 403, 429] {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let app = axum::Router::new().route(
                "/start",
                axum::routing::post(move || {
                    seen.fetch_add(1, Ordering::SeqCst);
                    async move {
                        (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            "quota refused sk-ant-1234567890abcdefghij\nsecret second line",
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/start", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = test_provider();
            p.retry_config.max_retries = 0;
            let error = p
                .start_upload_session(|this| this.client.post(&url))
                .await
                .expect_err("refusal");
            let message = error.to_string();
            assert!(message.contains(&status.to_string()), "{message}");
            assert!(message.contains("quota refused"), "{message}");
            assert!(!message.contains("may have completed"), "{message}");
            assert!(
                !message.contains("sk-ant-1234567890abcdefghij"),
                "{message}"
            );
            assert!(!message.contains("secret second line"), "{message}");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_timed_out_upload_session_is_not_allocated_again() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let app = axum::Router::new().route(
            "/start",
            axum::routing::post(move || {
                seen.fetch_add(1, Ordering::SeqCst);
                async {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    "{}"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/start", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = test_provider();
        let outcome = p
            .start_upload_session(|this| {
                this.client
                    .post(&url)
                    .timeout(std::time::Duration::from_millis(50))
            })
            .await;
        server.abort();
        assert!(
            matches!(outcome, Err(ProviderError::Timeout)),
            "{outcome:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// A refused connect never sent the create. A peer that accepts the
    /// request and then drops it may already have stored the name.
    ///
    /// A controlled resolution failure exercises reqwest's connect phase
    /// before any socket/request exists, independently of Windows SYN timing.
    /// The second phase uses a real peer that reads the request then closes.
    #[tokio::test]
    async fn create_meta_warns_only_after_the_request_is_sent() {
        let mut provider = test_provider();
        provider.connected = true;
        provider.retry_config.max_retries = 0;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        struct BeforeConnectFailure(Arc<AtomicUsize>);
        impl reqwest::dns::Resolve for BeforeConnectFailure {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "fixture refused resolution before a connection",
                    )
                    .into())
                })
            }
        }
        let resolutions = Arc::new(AtomicUsize::new(0));
        provider.client = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(BeforeConnectFailure(Arc::clone(&resolutions))))
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        provider.api_base = "http://not-sent.invalid".into();
        let error = provider
            .create_file_meta(None, "R", "empty", "", 0)
            .await
            .expect_err("a failed connect is not a published file");
        assert!(
            matches!(&error, ProviderError::ConnectionFailed(_)),
            "{error:?}"
        );
        assert!(
            resolutions.load(Ordering::SeqCst) > 0,
            "connect resolver was exercised"
        );
        let message = error.to_string();
        assert!(message.contains("Request failed"), "{message}");
        assert!(!message.contains("may have completed"), "{message}");

        // Restore the ordinary connector for the real accepted-request case.
        provider.client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            drop(socket);
        });
        provider.api_base = format!("http://{addr}");
        let message = provider
            .create_file_meta(None, "R", "empty", "", 0)
            .await
            .expect_err("a dropped create may already be stored")
            .to_string();
        assert!(message.contains("Request failed"), "{message}");
        assert!(message.contains("may have completed"), "{message}");
        assert!(
            message.contains("Check remote state before retrying"),
            "{message}"
        );
    }

    /// The default budget must not send the metadata POST again after the
    /// peer has accepted it and then dropped the socket. The zero-budget
    /// case above cannot see that replay.
    #[tokio::test]
    async fn create_meta_reset_is_not_replayed_on_the_default_budget() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let mut provider = test_provider();
        provider.connected = true;
        assert_eq!(
            provider.retry_config.max_retries,
            HttpRetryConfig::default().max_retries
        );
        assert!(provider.retry_config.max_retries > 0);
        provider.client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();

        let posts = Arc::new(AtomicUsize::new(0));
        let seen = posts.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => break,
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                while buf.len() < 16 * 1024 {
                    match tokio::time::timeout(
                        std::time::Duration::from_millis(500),
                        tokio::io::AsyncReadExt::read(&mut socket, &mut chunk),
                    )
                    .await
                    {
                        Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
                        Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
                    }
                    if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                if buf.starts_with(b"POST /drive/files ") {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
                drop(socket);
            }
        });
        provider.api_base = format!("http://{addr}");
        let message = provider
            .create_file_meta(None, "R", "empty", "", 0)
            .await
            .expect_err("a dropped create may already be stored")
            .to_string();
        server.abort();
        assert!(message.contains("Request failed"), "{message}");
        assert!(message.contains("may have completed"), "{message}");
        assert!(
            message.contains("Check remote state before retrying"),
            "{message}"
        );
        assert_eq!(posts.load(Ordering::SeqCst), 1, "{message}");
    }

    /// A new name is published once after stored content; uncertain outcomes
    /// neither replay metadata creation nor touch an unrelated existing file.
    #[tokio::test]
    async fn new_upload_publishes_once_after_stored_contents_without_replaying_uncertainty() {
        use axum::{
            http::{Method, StatusCode},
            response::IntoResponse,
        };
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        };
        for failure in [
            "start503",
            "startbroken",
            "starttimeout",
            "shard503",
            "finish503",
            "finishbroken",
            "emptyfinish",
            "create403",
            "create503",
            "createcommit503",
            "createtimeout",
            "createbroken",
            "success",
        ] {
            let pointer = Arc::new(Mutex::new("NONE".to_string()));
            let finished = Arc::new(AtomicBool::new(false));
            let calls = Arc::new(Mutex::new(Vec::new()));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let (stored, complete, observed, origin) = (
                pointer.clone(),
                finished.clone(),
                calls.clone(),
                base.clone(),
            );
            let app = axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (stored, complete, observed, origin) = (stored.clone(), complete.clone(), observed.clone(), origin.clone());
                async move {
                    let method = req.method().clone();
                    let path = req.uri().path().to_string();
                    let bytes = axum::body::to_bytes(req.into_body(), 1 << 16).await.unwrap();
                    observed.lock().unwrap().push(format!("{method} {path}"));
                    if method == Method::GET && path.ends_with("/files") {
                        return axum::Json(serde_json::json!({"files":[{"uuid":"EXISTING","plainName":"other","type":"txt","fileId":"OLD","bucket":"BUCKET"}]})).into_response();
                    }
                    if path.ends_with("/files/start") {
                        if failure == "starttimeout" { tokio::time::sleep(std::time::Duration::from_millis(400)).await; }
                        if failure == "start503" { return (StatusCode::SERVICE_UNAVAILABLE, "start uncertain").into_response(); }
                        if failure == "startbroken" { return (StatusCode::OK, "broken allocation").into_response(); }
                        return axum::Json(serde_json::json!({"uploads":[{"index":0,"uuid":"PART","url":format!("{origin}/shard")}]})).into_response();
                    }
                    if method == Method::PUT && path == "/shard" {
                        assert_eq!(bytes.len(), 8);
                        if failure == "shard503" { return (StatusCode::SERVICE_UNAVAILABLE, "shard uncertain").into_response(); }
                        return StatusCode::OK.into_response();
                    }
                    if path.ends_with("/files/finish") {
                        if failure == "finish503" { return (StatusCode::SERVICE_UNAVAILABLE, "finish uncertain").into_response(); }
                        if failure == "finishbroken" { return (StatusCode::OK, "broken finish").into_response(); }
                        complete.store(true, Ordering::SeqCst);
                        let id = if failure == "emptyfinish" { "" } else { "NEW" };
                        return axum::Json(serde_json::json!({"id":id})).into_response();
                    }
                    if method == Method::POST && path == "/drive/files" {
                        assert!(complete.load(Ordering::SeqCst), "name published before stored content");
                        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(body["fileId"], "NEW");
                        assert_eq!(body["size"], 8);
                        if failure == "create403" { return (StatusCode::FORBIDDEN, "create refused").into_response(); }
                        if failure == "create503" { return (StatusCode::SERVICE_UNAVAILABLE, "create uncertain").into_response(); }
                        *stored.lock().unwrap() = "NEW".into();
                        if failure == "createbroken" { return (StatusCode::OK, "broken create").into_response(); }
                        if failure == "createcommit503" { return (StatusCode::SERVICE_UNAVAILABLE, "lost acknowledgement").into_response(); }
                        if failure == "createtimeout" { tokio::time::sleep(std::time::Duration::from_millis(400)).await; }
                        return axum::Json(serde_json::json!({"uuid":"NEW_FILE"})).into_response();
                    }
                    (StatusCode::NOT_FOUND, "unexpected operation").into_response()
                }
            }));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = test_provider();
            p.connected = true;
            p.root_folder_id = "R".into();
            p.bucket = "BUCKET".into();
            p.api_base = base.clone();
            p.network_base_override = Some(base);
            p.client = reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_millis(150))
                .build()
                .unwrap();
            let local = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(local.path(), b"newbytes").unwrap();
            let progress = Arc::new(Mutex::new(Vec::new()));
            let report = progress.clone();
            let outcome = p
                .upload(
                    local.path().to_str().unwrap(),
                    "/new.txt",
                    Some(Box::new(move |a, b| report.lock().unwrap().push((a, b)))),
                )
                .await;
            assert_eq!(
                outcome.is_ok(),
                failure == "success",
                "{failure}: {outcome:?}"
            );
            if let Err(error) = &outcome {
                let message = error.to_string();
                if failure == "create503"
                    || failure == "createcommit503"
                    || failure == "createtimeout"
                    || failure == "createbroken"
                {
                    assert!(
                        message.contains("may have completed"),
                        "{failure}: {message}"
                    );
                    assert!(
                        message.contains("Check remote state before retrying"),
                        "{failure}: {message}"
                    );
                }
                if failure == "create403" {
                    assert!(
                        !message.contains("may have completed"),
                        "{failure}: {message}"
                    );
                }
            }
            let expected = if [
                "success",
                "createcommit503",
                "createtimeout",
                "createbroken",
            ]
            .contains(&failure)
            {
                "NEW"
            } else {
                "NONE"
            };
            assert_eq!(*pointer.lock().unwrap(), expected, "{failure}");
            let calls = calls.lock().unwrap().clone();
            assert!(
                !calls
                    .iter()
                    .any(|c| c.starts_with("DELETE ") || c.starts_with("PUT /drive/")),
                "{failure}: {calls:?}"
            );
            assert!(
                calls.iter().filter(|c| *c == "POST /drive/files").count() <= 1,
                "{failure}: {calls:?}"
            );
            assert!(
                calls.iter().filter(|c| c.ends_with("/files/start")).count() <= 1,
                "{failure}: {calls:?}"
            );
            assert_eq!(
                progress.lock().unwrap().contains(&(8, 8)),
                failure == "success",
                "{failure}"
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn empty_overwrite_refuses_before_mutation_and_keeps_the_original() {
        let (mut p, store, changes) = provider_on_drive(&[("EXISTING", "keep.txt", "S")]).await;
        let local = tempfile::NamedTempFile::new().unwrap();
        let outcome = p
            .upload(local.path().to_str().unwrap(), "/src/keep.txt", None)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(ref message)) if message.contains("the original was kept")),
            "{outcome:?}"
        );
        assert_eq!(store.lock().unwrap()[0].0, "EXISTING");
        assert!(changes.lock().unwrap().is_empty());
    }

    /// The listing is a snapshot: the server may move the UUID as it returns
    /// that snapshot. No allocation or UUID write may follow even then.
    #[tokio::test]
    async fn existing_name_refusal_cannot_write_a_target_moved_after_lookup() {
        use axum::{http::Method, response::IntoResponse};
        use std::sync::{Arc, Mutex};
        for contents in [b"".as_slice(), b"newbytes".as_slice()] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let observed = calls.clone();
            let moved = Arc::new(Mutex::new(false));
            let relocated = moved.clone();
            let app = axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (observed, relocated) = (observed.clone(), relocated.clone());
                async move {
                    let method = req.method().clone();
                    let path = req.uri().path().to_string();
                    observed.lock().unwrap().push(format!("{method} {path}"));
                    if method == Method::GET && path.ends_with("/files") {
                        // The old name was present at lookup; immediately
                        // afterwards the same UUID lives under another name.
                        *relocated.lock().unwrap() = true;
                        return axum::Json(serde_json::json!({"files":[{"uuid":"EXISTING","plainName":"keep","type":"txt","fileId":"OLD","bucket":"BUCKET"}]})).into_response();
                    }
                    (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "unexpected mutation").into_response()
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let mut p = test_provider();
            p.connected = true;
            p.root_folder_id = "R".into();
            p.api_base = base.clone();
            p.network_base_override = Some(base);
            let local = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(local.path(), contents).unwrap();
            let outcome = p
                .upload(local.path().to_str().unwrap(), "/keep.txt", None)
                .await;
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(ref message)) if message.contains("the original was kept")),
                "{outcome:?}"
            );
            assert!(
                *moved.lock().unwrap(),
                "the fixture moved the UUID after lookup"
            );
            assert!(
                calls
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|call| call.starts_with("GET ")),
                "{:?}",
                calls.lock().unwrap()
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_concurrent_create_is_already_exists_without_delete_or_replay() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let app = axum::Router::new().route(
            "/drive/files",
            axum::routing::post(move || {
                seen.fetch_add(1, Ordering::SeqCst);
                async {
                    (
                        axum::http::StatusCode::CONFLICT,
                        "name occupied concurrently",
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = test_provider();
        p.api_base = base;
        assert!(matches!(
            p.create_file_meta(Some("NEW"), "R", "keep", "txt", 8).await,
            Err(ProviderError::AlreadyExists(_))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.abort();
    }

    /// Internxt refuses a taken name and has no overwrite on rename or move, so
    /// there is no one-step replace. The answer is no, so the callers that need
    /// one (CLI `edit`, MCP `remote_edit`, the crypt marker paths) refuse before
    /// they write.
    #[tokio::test]
    async fn internxt_does_not_claim_an_atomic_replace() {
        let mut p = test_provider();
        assert!(!p.supports_atomic_replace().await.unwrap());
        assert!(!p.replace_sets_aside());
    }

    /// Internxt refuses a move or rename onto a taken name with 409, which
    /// reached the caller as a server error.
    #[test]
    fn a_taken_name_is_already_exists() {
        let taken = rename_refused(
            "Rename",
            reqwest::StatusCode::CONFLICT,
            r#"{"error":"File already exists"}"#,
            "/b.txt",
        );
        assert!(
            matches!(taken, ProviderError::AlreadyExists(_)),
            "{taken:?}"
        );
        let other = rename_refused("Rename", reqwest::StatusCode::BAD_GATEWAY, "", "/b.txt");
        assert!(matches!(other, ProviderError::ServerError(_)), "{other:?}");
    }

    /// An Internxt drive double over the root `R`, which holds the folders
    /// `src` (`S`) and `dst` (`D`), and `files` (uuid, name, folder) kept in
    /// memory. A move (PATCH) or a rename (PUT `/meta`) onto a name its
    /// folder holds answers 409, as Internxt does; a rename to a name
    /// starting with `fail`, and any change to a folder but a delete,
    /// answers 403. A rename to a name starting with `failsquat` also puts
    /// another `a.txt` (`SQ`) in `src`, as a second client taking the name
    /// meanwhile. A delete removes, and `POST /files` (the metadata of an
    /// upload) adds the file `NEW`. A file held in the folder `trash:F` is in
    /// the trash, trashed from `F`, and a purge from the trash removes it.
    /// Returns a provider on it, the files, and every change as `METHOD
    /// path`, a purge as `PURGE uuid`.
    #[allow(clippy::type_complexity)]
    async fn provider_on_drive(
        files: &[(&str, &str, &str)],
    ) -> (
        InternxtProvider,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_on_drive_with(&[("S", "src", "R"), ("D", "dst", "R")], files).await
    }

    /// [`provider_on_drive`] over the folders `folders` (uuid, name, parent)
    /// in place of `src` and `dst`. A folder is listed with its parent's
    /// uuid as `parentUuid`; a parent written `P@Q` lists the folder under
    /// `P` with `parentUuid` `Q`, as a defective listing would.
    #[allow(clippy::type_complexity)]
    async fn provider_on_drive_with(
        folders: &[(&str, &str, &str)],
        files: &[(&str, &str, &str)],
    ) -> (
        InternxtProvider,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (provider, _, store, changes) = provider_on_drive_tree(folders, files).await;
        (provider, store, changes)
    }

    /// [`provider_on_drive_with`], also returning the folders, which a test
    /// may change as another client would.
    #[allow(clippy::type_complexity)]
    async fn provider_on_drive_tree(
        folders: &[(&str, &str, &str)],
        files: &[(&str, &str, &str)],
    ) -> (
        InternxtProvider,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let folders: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(
            folders
                .iter()
                .map(|(uuid, name, parent)| {
                    (uuid.to_string(), name.to_string(), parent.to_string())
                })
                .collect(),
        ));
        let tree = Arc::clone(&folders);
        let store: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(
            files
                .iter()
                .map(|(uuid, name, folder)| {
                    (uuid.to_string(), name.to_string(), folder.to_string())
                })
                .collect(),
        ));
        let changes: Arc<Mutex<Vec<String>>> = Arc::default();
        let (items, seen) = (Arc::clone(&store), Arc::clone(&changes));
        let app = axum::Router::new().fallback(axum::routing::any(
            move |req: axum::extract::Request| {
                let (items, seen, folders) =
                    (Arc::clone(&items), Arc::clone(&seen), Arc::clone(&tree));
                async move {
                    let method = req.method().clone();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();
                    let body = axum::body::to_bytes(req.into_body(), 1 << 16).await.unwrap();
                    let args: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    let mut items = items.lock().unwrap();
                    let conflict = || {
                        (
                            axum::http::StatusCode::CONFLICT,
                            r#"{"error":"A file with this name already exists"}"#,
                        )
                            .into_response()
                    };
                    if method == axum::http::Method::GET {
                        let body = match path.as_str() {
                            // The trash, files only: a file trashed from the
                            // folder `F` is held with the folder `trash:F`.
                            "/drive/storage/trash/paginated" => {
                                let files: Vec<serde_json::Value> = items
                                    .iter()
                                    .filter(|_| query.contains("type=files"))
                                    .filter_map(|f| {
                                        let from = f.2.strip_prefix("trash:")?;
                                        let (stem, ext) = f.1.rsplit_once('.').unwrap();
                                        Some(serde_json::json!({
                                            "uuid": f.0, "plainName": stem, "type": ext,
                                            "folderUuid": from,
                                        }))
                                    })
                                    .collect();
                                serde_json::json!({ "result": files })
                            }
                            p if p.ends_with("/folders") => {
                                let parent = p
                                    .trim_start_matches("/drive/folders/v2/content/")
                                    .trim_end_matches("/folders");
                                let listed: Vec<serde_json::Value> = folders
                                    .lock()
                                    .unwrap()
                                    .iter()
                                    .filter(|f| f.2.split('@').next() == Some(parent))
                                    .map(|f| {
                                        let said = f.2.rsplit('@').next().unwrap_or("");
                                        serde_json::json!({
                                            "uuid": f.0, "plainName": f.1, "parentUuid": said,
                                        })
                                    })
                                    .collect();
                                serde_json::json!({ "folders": listed })
                            }
                            p => {
                                let folder = p
                                    .trim_start_matches("/drive/folders/v2/content/")
                                    .trim_end_matches("/files");
                                let files: Vec<serde_json::Value> = items
                                    .iter()
                                    .filter(|f| f.2 == folder)
                                    .map(|f| {
                                        let (stem, ext) = f.1.rsplit_once('.').unwrap();
                                        serde_json::json!({ "uuid": f.0, "plainName": stem, "type": ext })
                                    })
                                    .collect();
                                serde_json::json!({ "files": files })
                            }
                        };
                        return axum::Json(body).into_response();
                    }
                    if path == "/drive/storage/trash" {
                        let uuid = args["items"][0]["uuid"].as_str().unwrap_or("").to_string();
                        seen.lock().unwrap().push(format!("PURGE {uuid}"));
                        items.retain(|f| f.0 != uuid);
                        return axum::Json(serde_json::json!({})).into_response();
                    }
                    seen.lock().unwrap().push(format!("{method} {path}"));
                    if method == axum::http::Method::DELETE {
                        let uuid = path.rsplit('/').next().unwrap_or("");
                        items.retain(|f| f.0 != uuid);
                        return axum::Json(serde_json::json!({})).into_response();
                    }
                    if path.starts_with("/drive/folders/") {
                        return axum::http::StatusCode::FORBIDDEN.into_response();
                    }
                    if method == axum::http::Method::POST && path == "/drive/files" {
                        let name = format!(
                            "{}.{}",
                            args["plainName"].as_str().unwrap_or(""),
                            args["type"].as_str().unwrap_or("")
                        );
                        let folder = args["folderUuid"].as_str().unwrap_or("").to_string();
                        items.push(("NEW".into(), name, folder));
                        return axum::Json(serde_json::json!({ "uuid": "NEW" })).into_response();
                    }
                    let uuid = path
                        .trim_start_matches("/drive/files/")
                        .trim_end_matches("/meta")
                        .to_string();
                    let at = items.iter().position(|f| f.0 == uuid).unwrap();
                    let (name, folder) = if path.ends_with("/meta") {
                        let name = format!(
                            "{}.{}",
                            args["plainName"].as_str().unwrap_or(""),
                            args["type"].as_str().unwrap_or("")
                        );
                        if name.starts_with("fail") {
                            if name.starts_with("failsquat") {
                                items.push(("SQ".into(), "a.txt".into(), "S".into()));
                            }
                            return axum::http::StatusCode::FORBIDDEN.into_response();
                        }
                        (name, items[at].2.clone())
                    } else {
                        let folder = args["destinationFolder"].as_str().unwrap_or("").to_string();
                        (items[at].1.clone(), folder)
                    };
                    if items.iter().any(|f| f.0 != uuid && f.1 == name && f.2 == folder) {
                        return conflict();
                    }
                    items[at] = (uuid, name, folder);
                    axum::Json(serde_json::json!({})).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.root_folder_id = "R".to_string();
        provider.api_base = format!("http://{addr}");
        (provider, folders, store, changes)
    }

    /// A move to another folder onto a taken name moved the source there and
    /// only then had its rename refused (409): the source was left moved, the
    /// error saying nothing was done. It is now refused before any change.
    #[tokio::test]
    async fn a_move_onto_a_taken_name_is_refused_before_any_change() {
        let (mut provider, _, changes) =
            provider_on_drive(&[("FA", "a.txt", "S"), ("FB", "b.txt", "D")]).await;
        let outcome = provider.rename("/src/a.txt", "/dst/b.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        {
            let seen_changes = changes.lock().unwrap().clone();
            assert!(seen_changes.is_empty(), "{:?}", seen_changes);
        }
    }

    /// The move keeps the old name: with `/dst/a.txt` there Internxt refused
    /// it (409) and the rename of a file to the free `/dst/c.txt` failed as
    /// AlreadyExists. The rename goes first, in the source folder.
    #[tokio::test]
    async fn a_move_whose_destination_holds_the_old_name_renames_first() {
        let (mut provider, store, changes) =
            provider_on_drive(&[("FA", "a.txt", "S"), ("FA2", "a.txt", "D")]).await;
        provider
            .rename("/src/a.txt", "/dst/c.txt")
            .await
            .expect("rename then move");
        assert_eq!(
            *changes.lock().unwrap(),
            ["PUT /drive/files/FA/meta", "PATCH /drive/files/FA"]
        );
        let moved = store.lock().unwrap()[0].clone();
        assert_eq!((moved.1.as_str(), moved.2.as_str()), ("c.txt", "D"));
    }

    /// A folder rename that failed kept the ids cached under the old path:
    /// only a success forgot them. After a first step that went through and
    /// an undo that did not, `ls`, `mkdir` or `delete` under the old path
    /// then acted on the moved folder. They are forgotten after every
    /// outcome.
    #[tokio::test]
    async fn a_failed_folder_rename_forgets_the_ids_cached_under_it() {
        let (mut provider, _, _) = provider_on_drive(&[]).await;
        for (path, uuid) in [
            ("/src/sub", "SUB"),
            ("/src/sub/deep", "DEEP"),
            ("/src/keep", "K"),
        ] {
            provider.dir_cache_insert(
                path.to_string(),
                DirInfo {
                    uuid: uuid.to_string(),
                },
            );
        }
        let outcome = provider.rename("/src/sub", "/dst/sub2").await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(!provider.dir_cache.contains_key("/src/sub"));
        assert!(!provider.dir_cache.contains_key("/src/sub/deep"));
        assert!(provider.dir_cache.contains_key("/src/keep"));
    }

    fn insert_folders(provider: &mut InternxtProvider, folders: &[(&str, &str)]) {
        for (path, uuid) in folders {
            provider.dir_cache_insert(
                path.to_string(),
                DirInfo {
                    uuid: uuid.to_string(),
                },
            );
        }
    }

    /// A folder lookup falls back to another letter case and caches the
    /// spelling it was given, so `/SRC/Sub` can hold the id of `src/sub`. A
    /// rename forgot only its own spelling; an rmdir only its exact key,
    /// not even the folders under it. Every capitalization of the subtree
    /// goes; a sibling sharing the prefix stays.
    #[tokio::test]
    async fn a_rename_or_rmdir_forgets_the_ids_cached_under_any_case() {
        let (mut provider, _, _) = provider_on_drive(&[]).await;
        insert_folders(
            &mut provider,
            &[
                ("/src/sub", "SUB"),
                ("/SRC/Sub/deep", "DEEP"),
                ("/Src/keep", "K"),
            ],
        );
        let outcome = provider.rename("/src/sub", "/dst/sub2").await;
        assert!(outcome.is_err(), "{outcome:?}");
        let mut cached: Vec<&str> = provider.dir_cache.keys().map(String::as_str).collect();
        cached.sort();
        // `/src` and `/dst` were resolved on the way, and stay.
        assert_eq!(cached, ["/Src/keep", "/dst", "/src"]);

        let (mut provider, _, _) = provider_on_drive_with(&[("D", "docs", "R")], &[]).await;
        insert_folders(
            &mut provider,
            &[
                ("/docs", "D"),
                ("/Docs/sub", "SUB"),
                ("/docs/sub/deep", "DEEP"),
                ("/docsx", "X"),
            ],
        );
        provider.rmdir("/docs").await.expect("rmdir");
        let mut cached: Vec<&str> = provider.dir_cache.keys().map(String::as_str).collect();
        cached.sort();
        assert_eq!(cached, ["/docsx"]);
    }

    /// The purge after a delete looked the trash up by name alone: with
    /// `/src/a.txt` and `/dst/a.txt` both trashed, `delete_permanent` of
    /// `/dst/a.txt` purged `/src/a.txt`, listed first. It takes the item
    /// trashed from the path's folder, found by exact names; with no such
    /// folder nothing is purged.
    #[tokio::test]
    async fn a_permanent_delete_takes_the_trashed_item_of_its_own_folder() {
        let (mut provider, _, changes) = provider_on_drive(&[
            ("TS", "a.txt", "trash:S"),
            ("TD", "a.txt", "trash:D"),
            ("TB", "b.txt", "trash:D"),
        ])
        .await;
        assert!(provider
            .delete_permanent("/dst/a.txt")
            .await
            .expect("purge"));
        assert_eq!(*changes.lock().unwrap(), ["PURGE TD"]);
        assert!(!provider
            .delete_permanent("/DST/b.txt")
            .await
            .expect("no folder of that case"));
        assert_eq!(changes.lock().unwrap().len(), 1);
    }

    /// Two generations of `a.txt` trashed from `/dst`: the purge took the
    /// first one listed, which the trash cannot tell to be this path. It is
    /// refused, as Proton refuses it, and nothing is purged.
    #[tokio::test]
    async fn a_permanent_delete_refuses_two_trashed_items_of_one_name() {
        let (mut provider, _, changes) =
            provider_on_drive(&[("T1", "a.txt", "trash:D"), ("T2", "a.txt", "trash:D")]).await;
        let outcome = provider.delete_permanent("/dst/a.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::ServerError(ref m)) if m.contains("2 items")),
            "{outcome:?}"
        );
        {
            let seen_changes = changes.lock().unwrap().clone();
            assert!(seen_changes.is_empty(), "{:?}", seen_changes);
        }
    }

    /// `cd /docs` beside only `Docs` resolved to `Docs` through the case
    /// fallback and cached it as `/docs`. After another client made a real
    /// `docs`, `rm -r /docs` found `docs` exactly and then listed and
    /// deleted by path, which the cache still gave as `Docs`: it emptied
    /// `Docs`. A fallback caches nothing now, not even what a listing under
    /// it finds, and the tree goes by the uuid resolved exactly.
    #[tokio::test]
    async fn rm_r_after_a_fallback_cd_empties_only_the_folder_named() {
        let (mut provider, folders, store, changes) = provider_on_drive_tree(
            &[("X", "Docs", "R"), ("XS", "sub", "X")],
            &[("F1", "keep.txt", "X")],
        )
        .await;
        provider.cd("/docs").await.expect("cd through the fallback");
        provider
            .list("/docs")
            .await
            .expect("ls through the fallback");
        let spelled: Vec<String> = provider
            .dir_cache
            .keys()
            .filter(|k| k.starts_with("/docs"))
            .cloned()
            .collect();
        assert!(
            spelled.is_empty(),
            "cached through the fallback: {spelled:?}"
        );
        folders
            .lock()
            .unwrap()
            .push(("D".into(), "docs".into(), "R".into()));
        store
            .lock()
            .unwrap()
            .push(("F2".into(), "old.txt".into(), "D".into()));
        provider.rmdir_recursive("/docs").await.expect("rm -r");
        assert_eq!(
            *changes.lock().unwrap(),
            ["DELETE /drive/files/F2", "DELETE /drive/folders/D"]
        );
        assert!(store.lock().unwrap().iter().any(|f| f.0 == "F1"));
    }

    /// A recursive delete goes down by the uuids the listings give. A
    /// listing of `/docs` that names, as a subfolder, the drive root, `/docs`
    /// itself, or a folder whose parent is another folder must not take the
    /// delete there: it fails before it deletes anything in that folder, and
    /// never deletes outside `/docs`. A subfolder listed twice is deleted
    /// once.
    #[tokio::test]
    async fn a_recursive_delete_never_follows_a_folder_outside_it() {
        type Folders = &'static [(&'static str, &'static str, &'static str)];
        const CASES: [Folders; 3] = [
            &[("D", "docs", "R"), ("R", "up", "D")],
            &[("D", "docs", "R"), ("D", "again", "D")],
            &[("D", "docs", "R"), ("Y", "y", "R"), ("Y", "y", "D@R")],
        ];
        for folders in CASES {
            let (mut provider, _, changes) =
                provider_on_drive_with(folders, &[("K", "keep.txt", "R"), ("A", "a.txt", "D")])
                    .await;
            let outcome = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                provider.rmdir_recursive("/docs"),
            )
            .await
            .expect("the delete ends");
            let changes = changes.lock().unwrap().clone();
            assert!(outcome.is_err(), "{folders:?}: {changes:?}");
            assert!(changes.is_empty(), "{folders:?}: {changes:?}");
        }

        let (mut provider, _, changes) = provider_on_drive_with(
            &[("D", "docs", "R"), ("S", "sub", "D"), ("S", "sub", "D")],
            &[("A", "a.txt", "S")],
        )
        .await;
        provider
            .rmdir_recursive("/docs")
            .await
            .expect("a subfolder listed twice is deleted once");
        assert_eq!(
            *changes.lock().unwrap(),
            [
                "DELETE /drive/files/A",
                "DELETE /drive/folders/S",
                "DELETE /drive/folders/D"
            ]
        );
    }

    /// With only `Docs` there, `rm /docs/keep.txt` and `put /docs/keep.txt`
    /// resolved `/docs` to `Docs` through the fallback: the delete, and the
    /// delete before the upload, deleted `Docs/keep.txt`. A step that
    /// deletes resolves every folder on the path exactly.
    #[tokio::test]
    async fn a_delete_under_a_folder_of_another_case_is_refused() {
        let (mut provider, store, changes) =
            provider_on_drive_with(&[("X", "Docs", "R")], &[("F1", "keep.txt", "X")]).await;
        let outcome = provider.delete("/docs/keep.txt").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        let empty = tempfile::NamedTempFile::new().unwrap();
        let outcome = provider
            .upload(empty.path().to_str().unwrap(), "/docs/keep.txt", None)
            .await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        {
            let seen_changes = changes.lock().unwrap().clone();
            assert!(seen_changes.is_empty(), "{:?}", seen_changes);
        }
        assert_eq!(store.lock().unwrap().len(), 1);
    }

    /// Internxt is taken to keep `Docs` and `docs` as two folders: `rmdir
    /// /docs` beside only `Docs` found `Docs` ignoring the case and removed
    /// it. The folder removed is the one of the exact name.
    #[tokio::test]
    async fn rmdir_does_not_take_a_folder_of_another_case() {
        let (mut provider, _, changes) = provider_on_drive_with(&[("X", "Docs", "R")], &[]).await;
        for outcome in [
            provider.rmdir("/docs").await,
            provider.rmdir_recursive("/docs").await,
        ] {
            assert!(
                matches!(outcome, Err(ProviderError::NotFound(_))),
                "{outcome:?}"
            );
        }
        {
            let seen_changes = changes.lock().unwrap().clone();
            assert!(seen_changes.is_empty(), "{:?}", seen_changes);
        }
    }

    /// An upload used to delete its target first and match ignoring case:
    /// an upload of `a.txt` beside only `A.txt` deleted `A.txt`.
    /// `rm /src/A.TXT` deleted it too. Both take the exact name only.
    #[tokio::test]
    async fn an_upload_or_delete_does_not_take_a_file_of_another_case() {
        let (mut provider, store, changes) = provider_on_drive(&[("FA", "A.txt", "S")]).await;
        let empty = tempfile::NamedTempFile::new().unwrap();
        provider
            .upload(empty.path().to_str().unwrap(), "/src/a.txt", None)
            .await
            .expect("upload");
        let outcome = provider.delete("/src/A.TXT").await;
        assert!(
            matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        assert_eq!(*changes.lock().unwrap(), ["POST /drive/files"]);
        let names: Vec<String> = store.lock().unwrap().iter().map(|f| f.1.clone()).collect();
        assert_eq!(names, ["A.txt", "a.txt"]);
    }

    /// With `Docs` listed before `docs` and `Report.pdf` before
    /// `report.pdf`, the lookups took the first match ignoring the case:
    /// `/docs` walked into `Docs`, and `report.pdf` was `Report.pdf`. The
    /// name as spelled comes first, on whatever page it is.
    #[tokio::test]
    async fn lookups_take_the_name_as_spelled_before_another_case() {
        let (mut provider, _) = provider_on_paged_drive(vec![
            (
                ("R", "folders"),
                vec![
                    content_page(
                        "folders",
                        serde_json::json!([{ "uuid": "X", "plainName": "Docs" }]),
                        Some("cm9vdA=="),
                    ),
                    content_page(
                        "folders",
                        serde_json::json!([{ "uuid": "D", "plainName": "docs" }]),
                        None,
                    ),
                ],
            ),
            (
                ("D", "files"),
                vec![
                    content_page(
                        "files",
                        serde_json::json!([{ "uuid": "O", "plainName": "Report", "type": "pdf" }]),
                        Some("ZG9jcw+="),
                    ),
                    content_page(
                        "files",
                        serde_json::json!([{ "uuid": "F", "plainName": "report", "type": "pdf" }]),
                        None,
                    ),
                ],
            ),
        ])
        .await;
        assert_eq!(
            provider.resolve_folder_uuid("/docs").await.expect("docs"),
            "D"
        );
        let found = provider
            .find_file_in_folder("D", "report.pdf")
            .await
            .expect("lookup");
        assert_eq!(found.map(|(uuid, _, _)| uuid), Some("F".to_string()));
    }

    /// When the rename after the move failed, the file stayed in the new
    /// folder under its old name while the error said nothing of it. The
    /// move is undone.
    #[tokio::test]
    async fn a_move_whose_rename_fails_is_moved_back() {
        let (mut provider, store, changes) = provider_on_drive(&[("FA", "a.txt", "S")]).await;
        let outcome = provider.rename("/src/a.txt", "/dst/fail.txt").await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert_eq!(
            *changes.lock().unwrap(),
            [
                "PATCH /drive/files/FA",
                "PUT /drive/files/FA/meta",
                "PATCH /drive/files/FA"
            ]
        );
        let back = store.lock().unwrap()[0].clone();
        assert_eq!((back.1.as_str(), back.2.as_str()), ("a.txt", "S"));
    }

    /// The rename after the move failed, and so did the move back: another
    /// file took the old name in `src` meanwhile. The file stays in `dst`
    /// under its old name, and the error names both failures and that path
    /// (never the rename's refusal alone, which would say nothing changed).
    #[tokio::test]
    async fn a_move_whose_rename_and_undo_both_fail_says_where_the_file_is() {
        let (mut provider, store, changes) = provider_on_drive(&[("FA", "a.txt", "S")]).await;
        let outcome = provider.rename("/src/a.txt", "/dst/failsquat.txt").await;
        match &outcome {
            Err(ProviderError::Other(message)) => {
                assert!(message.contains("now at /dst/a.txt"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            *changes.lock().unwrap(),
            [
                "PATCH /drive/files/FA",
                "PUT /drive/files/FA/meta",
                "PATCH /drive/files/FA"
            ]
        );
        let file = store
            .lock()
            .unwrap()
            .iter()
            .find(|f| f.0 == "FA")
            .cloned()
            .unwrap();
        assert_eq!((file.1.as_str(), file.2.as_str()), ("a.txt", "D"));
    }

    #[test]
    fn a_name_keeps_its_leading_and_trailing_spaces() {
        // A name with a leading or trailing space is a name of its own, and a
        // name of spaces only is not the current folder.
        assert_eq!(InternxtProvider::normalize_path("/ a"), "/ a");
        assert_eq!(InternxtProvider::normalize_path("/a /b "), "/a /b ");
        let mut p = test_provider();
        p.current_path = "/Cloud".to_string();
        assert_eq!(p.resolve_path("   "), "/Cloud/   ");
        assert_eq!(p.resolve_path(" a"), "/Cloud/ a");
        assert_eq!(p.resolve_path("/a "), "/a ");
    }

    fn test_provider() -> InternxtProvider {
        let config = InternxtConfig {
            email: "alice@example.com".to_string(),
            password: SecretString::from("pw".to_string()),
            two_factor_code: None,
            initial_path: None,
        };
        InternxtProvider::new(config)
    }

    fn connect_account_for_test(provider: &mut InternxtProvider, uuid: &str, user_id: &str) {
        provider.connected = true;
        let user: AccessUser = serde_json::from_value(serde_json::json!({
            "uuid": uuid,
            "userId": user_id
        }))
        .unwrap();
        provider.apply_access_user(&user);
    }

    #[tokio::test]
    async fn internxt_identity_prefers_uuid_and_never_uses_email() {
        let mut provider = test_provider();
        assert!(provider.sync_namespace_identity().is_none());
        assert!(provider.account_email().is_none());

        connect_account_for_test(&mut provider, "uuid-a", "user-a");
        let stable = serde_json::json!(["internxt", "uuid-a"]).to_string();
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        assert!(!stable.contains("alice@example.com"));

        connect_account_for_test(&mut provider, "uuid-a", "user-a");
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );
        connect_account_for_test(&mut provider, "uuid-b", "user-a");
        assert_ne!(
            provider.sync_namespace_identity().as_deref(),
            Some(stable.as_str())
        );

        connect_account_for_test(&mut provider, "", "fallback-user");
        assert_eq!(
            provider.sync_namespace_identity().as_deref(),
            Some(
                serde_json::json!(["internxt", "fallback-user"])
                    .to_string()
                    .as_str()
            )
        );

        provider.disconnect().await.unwrap();
        assert!(provider.account_id.is_none());
        assert!(provider.account_email().is_none());
        assert!(provider.sync_namespace_identity().is_none());
    }

    #[test]
    fn normalize_path_resolves_dotdot_and_collapses_duplicates() {
        assert_eq!(InternxtProvider::normalize_path(""), "/");
        assert_eq!(InternxtProvider::normalize_path("."), "/");
        assert_eq!(InternxtProvider::normalize_path("/"), "/");
        assert_eq!(InternxtProvider::normalize_path("/a/b"), "/a/b");
        assert_eq!(InternxtProvider::normalize_path("a/./b"), "/a/b");
        assert_eq!(InternxtProvider::normalize_path("a/b/../c"), "/a/c");
        assert_eq!(InternxtProvider::normalize_path("/a/b/../../.."), "/");
        assert_eq!(InternxtProvider::normalize_path("//a///b//"), "/a/b");
    }

    #[test]
    fn split_path_handles_root_nested_and_bare() {
        assert_eq!(InternxtProvider::split_path("/file.txt"), ("/", "file.txt"));
        assert_eq!(InternxtProvider::split_path("/a/b/c"), ("/a/b", "c"));
        assert_eq!(InternxtProvider::split_path("bare"), ("/", "bare"));
        assert_eq!(InternxtProvider::split_path("/a/"), ("/", "a"));
    }

    #[test]
    fn resolve_path_handles_absolute_relative_and_parent() {
        let mut p = test_provider();
        p.current_path = "/documents/work".to_string();
        assert_eq!(p.resolve_path("/abs"), "/abs");
        assert_eq!(p.resolve_path("child"), "/documents/work/child");
        // ".." moves one level up
        assert_eq!(p.resolve_path(".."), "/documents");
        // from root, ".." stays at root
        p.current_path = "/".to_string();
        assert_eq!(p.resolve_path(".."), "/");
    }

    #[test]
    fn internxt_auth_failure_formats_empty_and_detailed_messages() {
        let empty = internxt_auth_failure("Internxt token expired or invalid", "");
        assert!(matches!(
            empty,
            ProviderError::AuthenticationFailed(ref msg)
                if msg == "Internxt token expired or invalid"
        ));

        let detailed = internxt_auth_failure("Internxt token refresh failed", "401: expired");
        assert!(matches!(
            detailed,
            ProviderError::AuthenticationFailed(ref msg)
                if msg == "Internxt token refresh failed: 401: expired"
        ));
    }

    #[test]
    fn extract_size_reads_number_string_and_defaults_to_zero() {
        use serde_json::json;
        assert_eq!(InternxtProvider::extract_size(&Some(json!(4096))), 4096);
        assert_eq!(InternxtProvider::extract_size(&Some(json!("8192"))), 8192);
        // Non-numeric string, wrong type, and absence all fall back to 0.
        assert_eq!(
            InternxtProvider::extract_size(&Some(json!("not a number"))),
            0
        );
        assert_eq!(InternxtProvider::extract_size(&Some(json!(true))), 0);
        assert_eq!(InternxtProvider::extract_size(&None), 0);
    }

    #[test]
    fn get_filename_prefers_plain_name_then_name_then_unnamed_and_appends_type() {
        let mk = |v: serde_json::Value| serde_json::from_value::<InternxtFile>(v).unwrap();

        // plainName + type -> "plainName.type"
        let f = mk(serde_json::json!({"uuid":"u","plainName":"report","type":"pdf"}));
        assert_eq!(InternxtProvider::get_filename(&f), "report.pdf");
        // plainName missing -> falls back to name
        let f = mk(serde_json::json!({"uuid":"u","name":"legacy","type":"txt"}));
        assert_eq!(InternxtProvider::get_filename(&f), "legacy.txt");
        // both missing -> "unnamed"
        let f = mk(serde_json::json!({"uuid":"u"}));
        assert_eq!(InternxtProvider::get_filename(&f), "unnamed");
        // empty type -> no trailing dot
        let f = mk(serde_json::json!({"uuid":"u","plainName":"folderlike","type":""}));
        assert_eq!(InternxtProvider::get_filename(&f), "folderlike");
    }

    #[test]
    fn split_name_ext_splits_on_last_dot_only() {
        assert_eq!(
            InternxtProvider::split_name_ext("a.txt"),
            ("a".to_string(), "txt".to_string())
        );
        assert_eq!(
            InternxtProvider::split_name_ext("archive.tar.gz"),
            ("archive.tar".to_string(), "gz".to_string())
        );
        // No extension.
        assert_eq!(
            InternxtProvider::split_name_ext("noext"),
            ("noext".to_string(), String::new())
        );
        // Leading dot (pos 0) is treated as a dotfile, not an extension.
        assert_eq!(
            InternxtProvider::split_name_ext(".hidden"),
            (".hidden".to_string(), String::new())
        );
    }

    /// One page of a folder content listing, as the drive answers it.
    fn content_page(kind: &str, items: serde_json::Value, next: Option<&str>) -> serde_json::Value {
        serde_json::json!({ kind: items, "nextCursor": next })
    }

    /// A provider connected to a local drive that serves the folder content
    /// listings of `pages`, keyed by (folder uuid, `folders` or `files`), one
    /// body per page. A request without a cursor gets the first page, one
    /// with cursor `c` the page after the one whose `nextCursor` was `c`, and
    /// an unknown cursor a 400, as Internxt does. The route version is not
    /// checked, so a client on the offset routes reads the first page again
    /// and again. Every request URI is recorded.
    async fn provider_on_paged_drive(
        pages: Vec<((&str, &str), Vec<serde_json::Value>)>,
    ) -> (
        InternxtProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let pages: Arc<HashMap<(String, String), Vec<serde_json::Value>>> = Arc::new(
            pages
                .into_iter()
                .map(|((uuid, kind), bodies)| ((uuid.to_string(), kind.to_string()), bodies))
                .collect(),
        );
        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&requests);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (pages, seen) = (Arc::clone(&pages), Arc::clone(&seen));
                async move {
                    let uri = req.uri().clone();
                    seen.lock().unwrap().push(uri.to_string());
                    let not_found = axum::http::StatusCode::NOT_FOUND.into_response();
                    let Some(rest) = uri.path().strip_prefix("/drive/folders/") else {
                        return not_found;
                    };
                    let rest = rest.strip_prefix("v2/").unwrap_or(rest);
                    let Some((uuid, kind)) = rest
                        .strip_prefix("content/")
                        .and_then(|r| r.split_once('/'))
                    else {
                        return not_found;
                    };
                    let Some(bodies) = pages.get(&(uuid.to_string(), kind.to_string())) else {
                        return not_found;
                    };
                    let cursor = url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
                        .find(|(k, _)| k == "cursor")
                        .map(|(_, v)| v.into_owned());
                    let at = match cursor {
                        None => Some(0),
                        Some(c) => bodies
                            .iter()
                            .position(|b| b["nextCursor"].as_str() == Some(c.as_str()))
                            .map(|i| i + 1),
                    };
                    match at.and_then(|i| bodies.get(i)) {
                        Some(body) => axum::Json(body.clone()).into_response(),
                        None => {
                            (axum::http::StatusCode::BAD_REQUEST, "Invalid cursor").into_response()
                        }
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.root_folder_id = "R".to_string();
        provider.current_folder_id = "R".to_string();
        provider.api_base = format!("http://{addr}");
        (provider, requests)
    }

    /// The offset routes are deprecated; the cursor routes hand out a
    /// `nextCursor` until the last page. A listing longer than one page lost
    /// every page after the first. The cursors are base64 (`+`, `/`, `=`), so
    /// they must reach the server encoded.
    #[tokio::test]
    async fn a_listing_reads_every_cursor_page() {
        let folder =
            |uuid: &str, name: &str| serde_json::json!({ "uuid": uuid, "plainName": name });
        let file = |uuid: &str, name: &str, ext: &str| serde_json::json!({ "uuid": uuid, "plainName": name, "type": ext, "size": "3" });
        let (mut provider, requests) = provider_on_paged_drive(vec![
            (
                ("R", "folders"),
                vec![
                    content_page(
                        "folders",
                        serde_json::json!([folder("A", "a"), folder("B", "b")]),
                        Some("Zm9s+/A="),
                    ),
                    content_page(
                        "folders",
                        serde_json::json!([folder("C", "c"), folder("D", "d")]),
                        Some("Zm9s+/B=="),
                    ),
                    content_page("folders", serde_json::json!([folder("E", "e")]), None),
                ],
            ),
            (
                ("R", "files"),
                vec![
                    content_page(
                        "files",
                        serde_json::json!([file("X", "x", "txt"), file("Y", "y", "txt")]),
                        Some("ZmlsZQ+/="),
                    ),
                    content_page("files", serde_json::json!([file("Z", "z", "bin")]), None),
                ],
            ),
        ])
        .await;

        let entries = provider.list("/").await.expect("list");
        let mut names: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
        names.sort();
        assert_eq!(names, ["a", "b", "c", "d", "e", "x.txt", "y.txt", "z.bin"]);
        assert_eq!(entries.iter().filter(|e| e.is_dir).count(), 5);

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 5, "{requests:?}");
        for uri in requests.iter() {
            assert!(uri.starts_with("/drive/folders/v2/content/R/"), "{uri}");
            assert!(!uri.contains("offset=") && !uri.contains("sort="), "{uri}");
            assert!(uri.contains("limit=") && uri.contains("order=ASC"), "{uri}");
        }
    }

    /// A server that hands back a cursor it already gave would make the
    /// listing loop forever or, cut short, look complete: it is an error.
    #[tokio::test]
    async fn a_repeated_cursor_fails_the_listing() {
        let (mut provider, _) = provider_on_paged_drive(vec![
            (
                ("R", "folders"),
                vec![
                    content_page(
                        "folders",
                        serde_json::json!([{ "uuid": "A", "plainName": "a" }]),
                        Some("same"),
                    ),
                    content_page(
                        "folders",
                        serde_json::json!([{ "uuid": "B", "plainName": "b" }]),
                        Some("same"),
                    ),
                ],
            ),
            (
                ("R", "files"),
                vec![content_page("files", serde_json::json!([]), None)],
            ),
        ])
        .await;

        match provider.list("/").await {
            Err(ProviderError::ServerError(message)) => {
                assert!(message.contains("cursor"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    }

    /// A page without its item array is not an empty folder.
    #[tokio::test]
    async fn a_page_without_its_items_fails_the_listing() {
        let (mut provider, _) = provider_on_paged_drive(vec![
            (
                ("R", "folders"),
                vec![serde_json::json!({ "nextCursor": null })],
            ),
            (
                ("R", "files"),
                vec![content_page("files", serde_json::json!([]), None)],
            ),
        ])
        .await;

        match provider.list("/").await {
            Err(ProviderError::ServerError(message)) => {
                assert!(message.contains("folders"), "{message}")
            }
            other => panic!("{other:?}"),
        }
    }

    /// Path lookups page too: a folder or a file past the first page was
    /// reported missing.
    #[tokio::test]
    async fn path_lookups_follow_the_cursor_past_the_first_page() {
        let (mut provider, _) = provider_on_paged_drive(vec![
            (
                ("R", "folders"),
                vec![
                    content_page("folders", serde_json::json!([{ "uuid": "A", "plainName": "archive" }]), Some("cm9vdA==")),
                    content_page("folders", serde_json::json!([{ "uuid": "D", "plainName": "docs" }]), None),
                ],
            ),
            (
                ("D", "files"),
                vec![
                    content_page("files", serde_json::json!([{ "uuid": "O", "plainName": "other", "type": "txt" }]), Some("ZG9jcw+=")),
                    content_page("files", serde_json::json!([{ "uuid": "F", "plainName": "report", "type": "pdf", "fileId": "net-F" }]), None),
                ],
            ),
        ])
        .await;

        assert_eq!(
            provider.resolve_folder_uuid("/docs").await.expect("docs"),
            "D"
        );
        let found = provider
            .find_file_in_folder("D", "report.pdf")
            .await
            .expect("lookup");
        assert_eq!(
            found.map(|(uuid, file_id, _)| (uuid, file_id)),
            Some(("F".to_string(), "net-F".to_string()))
        );
    }

    /// One answer of the local login server: status, body and the
    /// Retry-After header it sends, if any.
    type LoginAnswer = (u16, String, Option<&'static str>);

    /// Step 1's answer on a working account: an sKey and no 2FA.
    fn login_hands_out_an_s_key() -> LoginAnswer {
        let s_key = InternxtProvider::encrypt_text("00112233445566778899aabbccddeeff").unwrap();
        (
            200,
            serde_json::json!({ "hasKeys": true, "sKey": s_key, "tfa": false }).to_string(),
            None,
        )
    }

    /// A provider pointed at a local login server. Step 1 hands out an sKey,
    /// the CLI access endpoint answers `cli` and the web login fallback
    /// answers `web` (status and body). Every request is recorded as
    /// "METHOD path".
    async fn provider_on_login_server(
        cli: (u16, &str),
        web: (u16, &str),
    ) -> (
        InternxtProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        provider_on_login_steps(
            login_hands_out_an_s_key(),
            (cli.0, cli.1.to_string(), None),
            (web.0, web.1.to_string(), None),
        )
        .await
    }

    /// A provider pointed at a local login server that answers step 1
    /// (`/drive/auth/login`), the CLI access endpoint and the web login
    /// fallback with `login`, `cli` and `web`.
    async fn provider_on_login_steps(
        login: LoginAnswer,
        cli: LoginAnswer,
        web: LoginAnswer,
    ) -> (
        InternxtProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let answers: Arc<HashMap<&'static str, LoginAnswer>> = Arc::new(HashMap::from([
            ("/drive/auth/login", login),
            ("/drive/auth/cli/login/access", cli),
            ("/drive/auth/login/access", web),
            // The root holds the folder `target` alone.
            (
                "/drive/folders/v2/content/R/folders",
                (
                    200,
                    content_page(
                        "folders",
                        serde_json::json!([{"uuid": "T", "plainName": "target"}]),
                        None,
                    )
                    .to_string(),
                    None,
                ),
            ),
        ]));
        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&requests);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let (answers, seen) = (Arc::clone(&answers), Arc::clone(&seen));
                async move {
                    let path = req.uri().path().to_string();
                    seen.lock()
                        .unwrap()
                        .push(format!("{} {}", req.method(), path));
                    match answers.get(path.as_str()) {
                        Some((status, body, retry_after)) => {
                            let mut response = (
                                axum::http::StatusCode::from_u16(*status).unwrap(),
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                body.clone(),
                            )
                                .into_response();
                            if let Some(retry_after) = retry_after {
                                response.headers_mut().insert(
                                    axum::http::header::RETRY_AFTER,
                                    axum::http::HeaderValue::from_static(retry_after),
                                );
                            }
                            response
                        }
                        None => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.api_base = format!("http://{addr}");
        (provider, requests)
    }

    const TIER_402: (u16, &str) = (
        402,
        r#"{"message":"rclone access not allowed for this user tier"}"#,
    );

    /// The CLI access endpoint answers 402 to plans without CLI/Rclone access
    /// (after checking the credentials); the web login on the same gateway
    /// then logs in. It used to go to api.internxt.com, which hangs to a 504.
    #[tokio::test]
    async fn a_plan_without_cli_access_logs_in_through_the_gateway_web_login() {
        let mnemonic = ["abandon"; 11].join(" ") + " about";
        let access = serde_json::json!({
            "token": "t",
            "newToken": "nt",
            "user": {
                "email": "alice@example.com",
                "userId": "u1",
                "mnemonic": InternxtProvider::encrypt_text_with_key(&mnemonic, "pw").unwrap(),
                "rootFolderId": "R",
                "bucket": "b1",
                "bridgeUser": "alice@example.com",
                "uuid": "user-uuid",
            },
        })
        .to_string();
        let (mut provider, requests) = provider_on_login_server(TIER_402, (200, &access)).await;

        provider.connect().await.expect("connect");
        assert!(provider.is_connected());
        assert_eq!(provider.root_folder_id, "R");
        assert_eq!(provider.mnemonic.expose_secret(), mnemonic);
        assert_eq!(
            *requests.lock().unwrap(),
            [
                "POST /drive/auth/login",
                "POST /drive/auth/cli/login/access",
                "POST /drive/auth/login/access",
            ]
        );
    }

    /// Requested 265: a missing start folder connected at the root without a
    /// word, and the next write went there. Both logins open it: the CLI one
    /// and the web one a plan without CLI access falls back to.
    #[tokio::test]
    async fn a_start_folder_that_does_not_open_refuses_the_connect() {
        let mnemonic = ["abandon"; 11].join(" ") + " about";
        let access = serde_json::json!({
            "token": "t",
            "newToken": "nt",
            "user": {
                "email": "alice@example.com",
                "userId": "u1",
                "mnemonic": InternxtProvider::encrypt_text_with_key(&mnemonic, "pw").unwrap(),
                "rootFolderId": "R",
                "bucket": "b1",
                "bridgeUser": "alice@example.com",
                "uuid": "user-uuid",
            },
        })
        .to_string();
        for (login, cli) in [("CLI", (200, access.as_str())), ("web", TIER_402)] {
            let (mut provider, _) = provider_on_login_server(cli, (200, &access)).await;
            provider.config.initial_path = Some("/target".into());
            let opened = provider.connect().await;
            assert!(opened.is_ok(), "setup, {login} login: {opened:?}");
            assert_eq!(provider.current_folder_id, "T", "setup, {login} login");

            let (mut provider, _) = provider_on_login_server(cli, (200, &access)).await;
            provider.config.initial_path = Some("/missing".into());
            let outcome = provider.connect().await;
            super::super::assert_start_folder_refused(&outcome, &provider, "/missing");
            assert!(provider.token.expose_secret().is_empty(), "{login} login");
        }
    }

    /// The 402 comes after the credentials were accepted, so a fallback that
    /// then fails (the old host timed out to a 504) is not a credentials
    /// problem: the error says what failed, not "check credentials".
    #[tokio::test]
    async fn a_failed_fallback_after_the_plan_refusal_does_not_blame_the_credentials() {
        let (mut provider, _) =
            provider_on_login_server(TIER_402, (504, "<html>504 Gateway Time-out</html>")).await;

        match provider.connect().await {
            Err(ProviderError::ServerError(message)) => {
                assert!(
                    message.contains("does not include CLI/WebDAV/Rclone access"),
                    "{message}"
                );
                assert!(message.contains("504"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert!(!provider.is_connected());
    }

    /// A web login the server refuses for the account or the plan (402, 403)
    /// is a permission problem, named as such.
    #[tokio::test]
    async fn a_fallback_refused_for_the_plan_or_account_is_permission_denied() {
        for web in [
            (
                402,
                r#"{"message":"access not allowed for this user tier"}"#,
            ),
            (
                403,
                r#"{"message":"Your account has been blocked for security reasons. Please reach out to us","error":"ACCOUNT_BLOCKED"}"#,
            ),
        ] {
            let (mut provider, _) = provider_on_login_server(TIER_402, web).await;
            match provider.connect().await {
                Err(ProviderError::PermissionDenied(message)) => {
                    assert!(
                        message.contains("does not include CLI/WebDAV/Rclone access"),
                        "{message}"
                    );
                    assert!(message.contains(&web.0.to_string()), "{message}");
                }
                other => panic!("{web:?}: {other:?}"),
            }
        }
    }

    /// Only the server's own 401 blames the credentials.
    #[tokio::test]
    async fn only_a_401_blames_the_credentials() {
        let (mut provider, _) =
            provider_on_login_server(TIER_402, (401, r#"{"message":"Wrong login credentials"}"#))
                .await;
        match provider.connect().await {
            Err(ProviderError::AuthenticationFailed(message)) => {
                assert!(message.contains("Wrong login credentials"), "{message}")
            }
            other => panic!("{other:?}"),
        }

        let (mut provider, requests) = provider_on_login_server(
            (401, r#"{"message":"Wrong login credentials"}"#),
            (200, "{}"),
        )
        .await;
        match provider.connect().await {
            Err(ProviderError::AuthenticationFailed(message)) => {
                assert!(message.contains("Wrong login credentials"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(requests.lock().unwrap().len(), 2, "no fallback after a 401");
    }

    /// A CLI access endpoint that fails for another reason (a 5xx) is a
    /// server error, not an authentication failure with a plan note.
    #[tokio::test]
    async fn a_cli_endpoint_server_error_is_not_an_authentication_failure() {
        let (mut provider, requests) =
            provider_on_login_server((500, r#"{"message":"Internal server error"}"#), (200, "{}"))
                .await;
        match provider.connect().await {
            Err(ProviderError::ServerError(message)) => {
                assert!(message.contains("500"), "{message}")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(requests.lock().unwrap().len(), 2, "no fallback after a 500");
    }

    const RATE_LIMITED: &str =
        r#"{"statusCode":429,"message":"ThrottlerException: Too Many Requests"}"#;

    /// After many logins in a row the gateway answers 429 on step 1 itself.
    /// That is Internxt limiting logins, not a wrong password: the error says
    /// so, asks to retry later and keeps the wait the server asked for.
    #[tokio::test]
    async fn a_rate_limited_login_says_so_and_keeps_retry_after() {
        let (mut provider, requests) = provider_on_login_steps(
            (429, RATE_LIMITED.to_string(), Some("30")),
            (200, "{}".to_string(), None),
            (200, "{}".to_string(), None),
        )
        .await;
        match provider.connect().await {
            Err(ProviderError::ServerError(message)) => {
                assert!(message.contains("Internxt is limiting logins"), "{message}");
                assert!(message.contains("429"), "{message}");
                assert!(message.contains("retry in 30 seconds"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            *requests.lock().unwrap(),
            ["POST /drive/auth/login"],
            "no further login step after a 429"
        );

        let (mut provider, _) = provider_on_login_steps(
            (429, RATE_LIMITED.to_string(), None),
            (200, "{}".to_string(), None),
            (200, "{}".to_string(), None),
        )
        .await;
        match provider.connect().await {
            Err(ProviderError::ServerError(message)) => {
                assert!(message.contains("Internxt is limiting logins"), "{message}");
                assert!(message.contains("retry later"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The CLI access endpoint and the web login fallback read a 429 the same
    /// way as step 1.
    #[tokio::test]
    async fn every_login_step_reads_a_429_as_rate_limiting() {
        let rate_limited = || (429, RATE_LIMITED.to_string(), Some("12"));
        for (cli, web) in [
            (rate_limited(), (200, "{}".to_string(), None)),
            ((TIER_402.0, TIER_402.1.to_string(), None), rate_limited()),
        ] {
            let (mut provider, _) =
                provider_on_login_steps(login_hands_out_an_s_key(), cli, web).await;
            match provider.connect().await {
                Err(ProviderError::ServerError(message)) => {
                    assert!(message.contains("Internxt is limiting logins"), "{message}");
                    assert!(message.contains("retry in 12 seconds"), "{message}");
                }
                other => panic!("{other:?}"),
            }
        }
    }

    /// Step 1 classifies its other refusals like the later steps: only a 401
    /// blames the credentials, a 403 is the account refused, a 5xx or an
    /// unreadable answer is the server failing.
    #[tokio::test]
    async fn step_one_classifies_its_refusals_like_the_later_steps() {
        let unused = || (200, "{}".to_string(), None);
        type Expected = fn(&ProviderError) -> bool;
        let cases: [(LoginAnswer, Expected); 4] = [
            (
                (401, r#"{"message":"Wrong login credentials"}"#.to_string(), None),
                |e| matches!(e, ProviderError::AuthenticationFailed(m) if m.contains("Wrong login credentials")),
            ),
            (
                (403, r#"{"message":"Your account has been blocked for security reasons. Please reach out to us","error":"ACCOUNT_BLOCKED"}"#.to_string(), None),
                |e| matches!(e, ProviderError::PermissionDenied(m) if m.contains("403")),
            ),
            (
                (503, "<html>503 Service Temporarily Unavailable</html>".to_string(), None),
                |e| matches!(e, ProviderError::ServerError(m) if m.contains("503")),
            ),
            (
                (200, "<html>not json</html>".to_string(), None),
                |e| matches!(e, ProviderError::ServerError(_)),
            ),
        ];
        let mut wrong = Vec::new();
        for (login, expected) in cases {
            let label = format!("{} {}", login.0, login.1);
            let (mut provider, _) = provider_on_login_steps(login, unused(), unused()).await;
            match provider.connect().await {
                Err(e) if expected(&e) => {}
                other => wrong.push(format!("{label}: {other:?}")),
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A login server nobody answers on is a connection failure at step 1.
    #[tokio::test]
    async fn an_unreachable_login_server_is_a_connection_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let mut provider = test_provider();
        provider.api_base = format!("http://{addr}");
        match provider.connect().await {
            Err(ProviderError::ConnectionFailed(_)) => {}
            other => panic!("{other:?}"),
        }
    }

    const SETUP_PENDING: &str =
        r#"{"code":"AccountSetupPending","message":"Account not ready","token":"response-secret"}"#;

    #[tokio::test]
    async fn pending_setup_in_every_login_step_explains_the_email_link() {
        let unused = || (200, "{}".to_string(), None);
        for status in [401, 403] {
            for step in 0..3 {
                let pending = || (status, SETUP_PENDING.to_string(), None);
                let (login, cli, web) = match step {
                    0 => (pending(), unused(), unused()),
                    1 => (login_hands_out_an_s_key(), pending(), unused()),
                    _ => (
                        login_hands_out_an_s_key(),
                        (TIER_402.0, TIER_402.1.to_string(), None),
                        pending(),
                    ),
                };
                let (mut provider, requests) = provider_on_login_steps(login, cli, web).await;
                let error = provider.connect().await.unwrap_err();
                let message = match error {
                    ProviderError::AuthenticationFailed(message) if status == 401 => message,
                    ProviderError::PermissionDenied(message) if status == 403 => message,
                    other => panic!("{other:?}"),
                };
                assert!(
                    message.contains("account setup")
                        && message.contains("email")
                        && message.contains("link"),
                    "step {step}: {message}"
                );
                assert!(!message.contains("response-secret"));
                assert!(!provider.is_connected());
                assert_eq!(
                    requests.lock().unwrap().len(),
                    step + 1,
                    "no further login after pending setup"
                );
            }
        }
    }

    #[test]
    fn pending_setup_requires_the_exact_top_level_json_code() {
        for body in [
            r#"{"message":"AccountSetupPending"}"#,
            r#"{"code":"AccountSetupPendingOther"}"#,
            r#"{"code":"accountsetuppending"}"#,
            r#"{"error":{"code":"AccountSetupPending"}}"#,
            r#"{"code":["AccountSetupPending"]}"#,
            r#"{"code":"AccountSetupPending""#,
        ] {
            let error =
                internxt_login_refused("fixture login", reqwest::StatusCode::FORBIDDEN, None, body);
            assert!(
                matches!(error, ProviderError::PermissionDenied(ref message) if !message.contains("using the link")),
                "{error:?}"
            );
        }
    }

    #[test]
    fn pending_code_cannot_override_plan_rate_limit_or_server_errors() {
        for status in [402, 429, 500, 502, 503] {
            let error = internxt_login_refused(
                "fixture login",
                reqwest::StatusCode::from_u16(status).unwrap(),
                Some("12"),
                SETUP_PENDING,
            );
            match error {
                ProviderError::PermissionDenied(message) if status == 402 => {
                    assert!(!message.contains("using the link"))
                }
                ProviderError::ServerError(message) => {
                    assert!(!message.contains("using the link"));
                    if status == 429 {
                        assert!(message.contains("retry in 12 seconds"));
                    } else {
                        assert!(message.contains(&status.to_string()));
                    }
                }
                other => panic!("{status}: {other:?}"),
            }
        }
    }

    /// Once the contents are stored, a Stop does not keep the file from being
    /// published, also when that is refused at first.
    #[tokio::test]
    async fn a_stop_after_the_contents_still_publishes_the_file() {
        use crate::providers::copy_stop::{fixture, stoppable};
        let origin = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
        let shard = std::sync::Arc::clone(&origin);
        let (base, seen) = fixture::serve(move |request, nth| {
            if request.contains("/files/start") {
                let url = shard.get().unwrap();
                let body =
                    format!(r#"{{"uploads":[{{"index":0,"uuid":"P","url":"{url}/shard"}}]}}"#);
                return fixture::reply(200, body);
            }
            if request.contains("/files/finish") {
                return fixture::reply(200, r#"{"id":"NEW"}"#);
            }
            if request.starts_with("POST /drive/files ") {
                let status = if nth == 1 { 429 } else { 200 };
                return fixture::reply(status, r#"{"uuid":"NEW_FILE"}"#);
            }
            fixture::reply(200, r#"{"files":[]}"#)
        })
        .await;
        origin.set(base.clone()).unwrap();
        let mut provider = test_provider();
        provider.connected = true;
        provider.root_folder_id = "R".into();
        provider.bucket = "BUCKET".into();
        provider.api_base = base.clone();
        provider.network_base_override = Some(base);
        let local = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(local.path(), b"newbytes").unwrap();
        seen.stop_on(Some("POST /drive/files "));
        let upload = provider.upload(local.path().to_str().unwrap(), "/new.txt", None);
        stoppable(seen.as_ref(), upload).await.expect("published");
        assert_eq!(seen.count("POST /drive/files "), 2);
    }

    /// A file in several parts, or one that arrives short, never takes the
    /// place of the local copy; a whole one does.
    #[tokio::test]
    async fn a_download_that_is_not_the_whole_file_leaves_the_local_copy() {
        use crate::providers::copy_stop::fixture;
        for (parts, size, whole) in [(1, 8, true), (2, 16, false), (1, 9, false), (0, 0, true)] {
            let origin = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
            let shard = std::sync::Arc::clone(&origin);
            let (base, _seen) = fixture::serve(move |request, _| {
                if request.contains("/info ") {
                    let url = shard.get().unwrap();
                    let shards: Vec<_> = (0..parts)
                        .map(|index| serde_json::json!({"index": index, "hash": "h", "url": format!("{url}/shard")}))
                        .collect();
                    let info = serde_json::json!({"index": "ab".repeat(32), "size": size, "shards": shards});
                    return fixture::reply(200, info.to_string());
                }
                if request.contains("/shard ") {
                    return fixture::reply(200, "8 bytes!");
                }
                let file = serde_json::json!({"uuid": "F", "fileId": "ID", "bucket": "b0", "plainName": "big", "type": "bin", "size": size.to_string()});
                fixture::reply(200, serde_json::json!({"files": [file]}).to_string())
            })
            .await;
            origin.set(base.clone()).unwrap();
            let mut provider = test_provider();
            provider.connected = true;
            provider.root_folder_id = "R".into();
            provider.api_base = base.clone();
            provider.network_base_override = Some(base);
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("big.bin");
            std::fs::write(&local, b"the local copy").unwrap();
            let result = provider
                .download("/big.bin", local.to_str().unwrap(), None)
                .await;
            let kept = std::fs::read(&local).unwrap() == b"the local copy";
            assert_eq!(
                (result.is_ok(), kept),
                (whole, !whole),
                "{parts} parts: {result:?}"
            );
            if size == 0 {
                // A folder in its place: the empty file cannot be put there.
                let taken = dir.path().join("taken");
                std::fs::create_dir(&taken).unwrap();
                std::fs::write(taken.join("inside"), b"kept").unwrap();
                let result = provider
                    .download("/big.bin", taken.to_str().unwrap(), None)
                    .await;
                assert!(result.is_err(), "an empty file that was not written");
            }
        }
    }
}
