//! Jottacloud Storage Provider
//!
//! Implements StorageProvider for Jottacloud using the JFS REST API.
//! Authentication: Personal Login Token → OIDC discovery → OAuth2 token exchange.
//! API reference: rclone Jottacloud backend (no official docs available).
//!
//! JFS Base: https://jfs.jottacloud.com/jfs/
//! API Base: https://api.jottacloud.com/
//! Path: /{username}/{device}/{mountpoint}/{path}
//! Upload: two-phase (allocate → upload)
//! Listing: XML format parsed with quick-xml

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::providers::HttpResultExt;
use async_trait::async_trait;
use base64::Engine;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::collections::HashMap;
use std::time::Instant;
use tracing::info;

use super::{
    sanitize_api_error, send_with_retry, HttpRetryConfig, JottacloudConfig, ProviderError,
    ProviderType, RemoteEntry, ShareLinkOptions, ShareLinkResult, StorageInfo, StorageProvider,
};

const JFS_BASE: &str = "https://jfs.jottacloud.com/jfs";
/// Direct uploads (rclone-compatible): `{UPLOAD_BASE}/{user}/{device}/{mountpoint}/{path}`.
const UPLOAD_BASE: &str = "https://up.jottacloud.com/jfs";
const API_BASE: &str = "https://api.jottacloud.com";
/// The recycle bin is a mountpoint of the device, alongside Archive and Sync.
const TRASH_MOUNTPOINT: &str = "Trash";

/// Why a login stopped when no credential vault could be opened, and what
/// to do: it stops before the login token is sent. It says only what this
/// attempt knows: it did not send the token, which may still have been used
/// elsewhere or have expired.
pub(crate) const NO_VAULT_FOR_LOGIN: &str = "jottacloud: no credential vault could be opened, so the login token cannot be stored; unlock or repair the vault and try again (this attempt did not send the login token)";

fn jotta_log(msg: &str) {
    info!("[JOTTACLOUD] {}", msg);
}

fn mask_credential(value: &str) -> String {
    if value.is_empty() {
        return value.to_string();
    }
    if let Some(at) = value.find('@') {
        let local = &value[..at];
        let domain = &value[at..];
        let visible = local.floor_char_boundary(3);
        format!("{}***{}", &local[..visible], domain)
    } else if value.len() <= 3 {
        "***".to_string()
    } else {
        format!("{}***", &value[..value.floor_char_boundary(3)])
    }
}

// ─── Auth Types ─────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct LoginToken {
    username: Option<String>,
    auth_token: Option<String>,
    #[serde(alias = "wellKnownLink")]
    well_known_link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OidcConfig {
    token_endpoint: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

// ─── API Types ──────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct CustomerInfo {
    username: Option<String>,
    #[serde(default)]
    usage: i64,
    #[serde(default)]
    quota: i64,
}

// ─── Provider ───────────────────────────────────────────────────────────

/// Outcome of a trash restore. Every count is server-confirmed: a file is
/// "restored" only when its cphash POST 2xx'd against a tombstone, and a
/// directory is "restored" only when mkDir's answer came back without the
/// `deleted` attribute. Children found already live are counted apart and
/// never as work we produced.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct TrashRestoreReport {
    pub files_restored: u32,
    pub files_already_present: u32,
    pub dirs_restored: u32,
    /// `path: reason` for every entry that could not be restored.
    pub failed: Vec<String>,
}

/// One child of a folder listing, tombstone-aware. `deleted` mirrors the
/// `deleted` attribute: tombstoned children still sit in Trash; live ones
/// were already restored (by us earlier or by someone else).
#[derive(Debug, Clone, PartialEq)]
enum TombstoneChild {
    Folder {
        name: String,
        deleted: bool,
    },
    /// `revision` is the tombstone's (size, md5, created, modified).
    File {
        name: String,
        deleted: bool,
        revision: Option<(u64, String, String, String)>,
    },
}

/// A file collected by the restore walk: path under the mountpoint, whether
/// it still carries the `deleted` stamp, and its tombstone revision.
struct WalkedFile {
    path: String,
    deleted: bool,
    revision: Option<(u64, String, String, String)>,
}

/// What a look at one JFS path found.
enum JfsLook {
    /// A folder, or a completed file.
    Entry(Box<RemoteEntry>),
    /// Nothing there (a 404, or a file in the trash).
    Absent,
    /// A file whose upload has not completed: not listed, but its name is
    /// taken.
    IncompleteUpload,
}

/// Rotated refresh chains this process could not persist, by owning account
/// and vault key. Jotta consumes a chain at every exchange, so a rotation the
/// partition refused (an account that was locked meanwhile) is the only live
/// chain left: it is kept here, zeroized on drop, and read before the stored
/// one by that account only, until an exchange persists the next rotation.
/// It does not outlive the process; what it covers is a disconnect, which
/// clears the provider's own copy.
static PENDING_ROTATIONS: std::sync::LazyLock<std::sync::Mutex<PendingRotations>> =
    std::sync::LazyLock::new(Default::default);

/// The chain of each (owning account, vault key) a rotation could not store.
/// The JSON also holds, under [`PENDING_BASE`], the refresh token the key held
/// when the rotation was filed (empty for an empty key; the field is absent
/// when that was unknown): a key that holds anything else was written from
/// outside since (an import, a restore), and that chain wins.
type PendingRotations = HashMap<(Option<i64>, String), zeroize::Zeroizing<String>>;

/// The field of a pending rotation's JSON that holds its key's stored refresh
/// token when it was filed; see [`PendingRotations`].
const PENDING_BASE: &str = "base_refresh_token";

/// The field of a pending rotation's JSON that holds how many times its key
/// had been deleted, by any process, when the connection that filed it
/// began ([`crate::user_partitions::chain_deletions`]): a count that moved
/// since is a sign-out or a deleted profile, and the rotation is dropped.
const PENDING_GEN: &str = "chain_deletions";

/// The key a pending rotation's chain was loaded from, when that is not its
/// own key, and that key's deletion count when its connection began
/// ([`PENDING_GEN`]): a deletion of either key since drops it.
const PENDING_SOURCE: &str = "source_account";
const PENDING_SOURCE_GEN: &str = "source_chain_deletions";

/// The field of a pending rotation's JSON that holds the refresh token its
/// connection's exchange consumed: the predecessor the rotated chain
/// replaced. A key still holding it was not written from outside, it only
/// missed the write, so the rotation stays and is handed out in its place.
const PENDING_CONSUMED: &str = "consumed_refresh_token";

/// The refresh tokens a pending rotation's exchanges consumed, as its
/// `PENDING_CONSUMED` field holds them: one string for a rotation filed
/// before the list, an array once rotations accumulate.
fn consumed_tokens_of(value: &serde_json::Value) -> Vec<String> {
    let field = &value[PENDING_CONSUMED];
    if let Some(one) = field.as_str() {
        return if one.is_empty() {
            Vec::new()
        } else {
            vec![one.to_string()]
        };
    }
    field
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// What [`JottacloudProvider::write_rotation`] did with each key.
#[derive(Default)]
struct PersistOutcome {
    /// The keys every copy of the rotated chain was written to.
    written: Vec<String>,
    /// The keys left alone: they hold a chain written from outside since.
    replaced: Vec<String>,
    /// The keys not written because a deletion of the key, or of the one
    /// the chain was loaded from, began since the checks before the write.
    deleted: Vec<String>,
    /// The keys whose copy was written while the legacy owner's other copy
    /// did not follow: the rotation stays pending for the other's reader.
    unfollowed: Vec<String>,
    /// The refresh token each key held when it was read before the write.
    read: HashMap<String, zeroize::Zeroizing<String>>,
}

/// What [`JottacloudProvider::load_refresh_chain`] read for one key.
enum LoadedChain {
    /// A chain to exchange.
    Chain(Loaded),
    /// Nothing to exchange: what the key held when it was read
    /// ([`chain_signin_key`], empty for no chain), `None` when it was not
    /// read. A key can hold a chain that is not handed out (one with no
    /// token endpoint or user), so nothing handed out is not an empty key.
    Nothing(Option<String>),
    /// The key, its pending rotation or its deletions kept changing while
    /// they were read: nothing is handed out, and nothing else should be
    /// spent instead.
    Busy,
    /// The key has a chain that cannot be used now, for the reason given: a
    /// deletion of it, or of the key its kept rotation was loaded from, is
    /// running or cannot be read, or the key cannot be read while a rotation
    /// is kept for it. Nothing is handed out, and nothing else should be
    /// spent instead: the chain is still there for a retry.
    Withheld(String),
}

/// A chain [`LoadedChain::Chain`] hands out.
struct Loaded {
    /// Its refresh token, token endpoint and username.
    chain: (String, String, String),
    /// The refresh token its key holds (empty for none).
    stored_token: String,
    /// The sign-in fields its key holds ([`chain_signin_key`]).
    stored_key: String,
    /// The key's deletion count it was read with.
    generation: u64,
    /// The [`DELETED_CHAINS`] clock it was read with: a delete of the key in
    /// this process before the read removed some other chain, one after it
    /// removed this one.
    clock: u64,
    /// For a kept rotation whose chain was loaded from another key
    /// ([`PENDING_SOURCE`]): that key, and its deletion count when the
    /// rotation's connection began, still its count when it was handed out.
    source: Option<(String, u64)>,
}

/// What [`JottacloudProvider::hand_out`] hands out: the chain, the refresh
/// token its key holds, and [`Loaded::source`].
type HandedOut = ((String, String, String), String, Option<(String, u64)>);

#[cfg(test)]
impl LoadedChain {
    fn chain(self) -> Option<((String, String, String), String)> {
        match self {
            Self::Chain(loaded) => Some((loaded.chain, loaded.stored_token)),
            Self::Nothing(_) | Self::Busy | Self::Withheld(_) => None,
        }
    }
}

/// What became of the deletions of a key since a connection read their
/// count, by any process ([`crate::user_partitions::chain_deletions`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeletionState {
    /// None completed since, and none runs.
    Unchanged,
    /// One completed since (or one its process left unfinished, which may
    /// have): the chain read before it is the authorization it removed.
    Moved,
    /// One is running, or the count cannot be read now, or it was not read
    /// when the connection began: what becomes of the key is not known yet.
    Unsettled,
}

/// [`DeletionState`] of `account` of `owner`, against `began`, the count
/// its connection read.
fn deletion_state(owner: Option<i64>, account: &str, began: Option<u64>) -> DeletionState {
    let Some(began) = began else {
        return DeletionState::Unsettled;
    };
    let Some(store) = crate::credential_store::CredentialStore::from_cache() else {
        return DeletionState::Unsettled;
    };
    match crate::user_partitions::chain_deletions(&store, owner, account) {
        Ok(now) if now.generation != began => DeletionState::Moved,
        Ok(now) if now.settled() => DeletionState::Unchanged,
        _ => DeletionState::Unsettled,
    }
}

/// The refresh token of a stored chain's JSON, empty for no chain.
fn stored_refresh_token(json: Option<&str>) -> String {
    json.and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        .and_then(|v| v["refresh_token"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The token endpoint as it may be logged: scheme, host and path only. A
/// saved chain's `token_endpoint` can carry userinfo or a query parameter
/// with a secret, and neither is printed.
fn endpoint_for_log(te: &str) -> String {
    url::Url::parse(te)
        .map(|u| {
            format!(
                "{}://{}{}",
                u.scheme(),
                u.host_str().unwrap_or(""),
                u.path()
            )
        })
        .unwrap_or_else(|_| "<unparseable>".to_string())
}

/// What says a stored chain can still sign the profile in and where: its
/// refresh token and token endpoint together. An import that repairs one of
/// them under an unchanged token is a change the token alone misses.
fn chain_signin_key(json: Option<&str>) -> String {
    let Some(v) = json.and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok()) else {
        return String::new();
    };
    let rt = v["refresh_token"].as_str().unwrap_or_default();
    let te = v["token_endpoint"].as_str().unwrap_or_default();
    let un = v["username"].as_str().unwrap_or_default();
    if rt.is_empty() && te.is_empty() && un.is_empty() {
        String::new()
    } else {
        format!("{rt}\u{1f}{te}\u{1f}{un}")
    }
}

/// The one owner a chain's pending rotation and its deletion are recorded
/// under: the storage the chain lives in. The explicit legacy scope
/// (`LEGACY_ONLY_ACCOUNT`), no account, and the legacy owner's account all
/// read and write the shared vault copy, so all three are `None`: a delete
/// through any of them stops a rotation of the others. Any other account's
/// chain is its own. Reading which account is the legacy owner can fail.
fn chain_owner(user: Option<i64>) -> Result<Option<i64>, String> {
    match user {
        None => Ok(None),
        Some(user) if user == crate::user_partitions::LEGACY_ONLY_ACCOUNT => Ok(None),
        Some(user) => {
            let (_, shared) = crate::user_partitions::credential_owner_and_fallback(Some(user))?;
            Ok((!shared).then_some(user))
        }
    }
}

/// When each stored chain was last deleted in this process, by (owning
/// account, vault key), on a clock only deletions move. A connection keeps the
/// clock it began at (`chain_since`): what it rotates afterwards is not written
/// to a key deleted since, so an exchange that was waiting on Jotta while the
/// profile was deleted or signed out does not store its chain again.
static DELETED_CHAINS: std::sync::LazyLock<std::sync::Mutex<DeletedChains>> =
    std::sync::LazyLock::new(Default::default);

#[derive(Default)]
struct DeletedChains {
    clock: u64,
    at: HashMap<(Option<i64>, String), u64>,
}

impl DeletedChains {
    /// Whether `account` of `owner` was deleted after `since`.
    fn deleted_since(&self, owner: Option<i64>, account: &str, since: u64) -> bool {
        self.at
            .get(&(owner, account.to_string()))
            .is_some_and(|&at| at > since)
    }
}

fn deletion_clock() -> u64 {
    crate::credential_store::expect_off_worker("deletion_clock");
    DELETED_CHAINS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clock
}

pub(crate) fn is_refresh_chain(account: &str) -> bool {
    account == "jottacloud_refresh" || account.starts_with("jottacloud_refresh_")
}

/// Run `delete`, the removal of every stored copy (vault and partition) of the
/// chain `account` of `user` (`None`: no account, never one activated since
/// the caller read it): a sign-out or a deleted profile. Once it succeeds the rotation this process kept for it is
/// dropped, since it is read ahead of the stored one and a reconnect would
/// store it again, and the deletion is recorded for the connections that began
/// before it. A rotation is written under the same lock, so it lands wholly
/// before the delete, which removes it, or after, and skips the key; a
/// connection reads the clock under it too, so none begins halfway through
/// and reads a copy not yet removed. Any other account is not a refresh chain
/// and is only deleted.
pub(crate) fn delete_refresh_chain<E: From<String>>(
    store: &crate::credential_store::CredentialStore,
    user: Option<i64>,
    account: &str,
    delete: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    if !is_refresh_chain(account) {
        return delete();
    }
    // Before anything is deleted: an owner that cannot be read records nothing.
    let key = (chain_owner(user).map_err(E::from)?, account.to_string());
    crate::user_partitions::settle_unended_chain_deletions(store);
    let mut deleted = DELETED_CHAINS.lock().unwrap_or_else(|e| e.into_inner());
    // Recorded where every process reads it ([`crate::user_partitions::ChainDeletions`]):
    // running before anything is deleted, so no process hands out a rotation
    // kept for this key while the delete runs; completed once it succeeded,
    // so the rotation is dropped there when it is next read; taken back when
    // it failed, so the rotation, the key's only live chain, stays usable. A
    // deletion that cannot be recorded deletes nothing.
    let deletion =
        crate::user_partitions::begin_chain_deletion(store, key.0, account).map_err(E::from)?;
    let deleted_now = delete();
    if let Err(e) = crate::user_partitions::end_chain_deletion(
        store,
        key.0,
        account,
        deletion,
        deleted_now.is_ok(),
    ) {
        // Over all the same: the next read of the key's deletions in this
        // process counts it as completed, and so does any other process
        // once this one is gone. Until then every other process takes it for
        // one still running, so this one settles it again at its next
        // connection or deletion ([`crate::user_partitions::settle_unended_chain_deletions`]).
        jotta_log(&format!(
            "Deletion of {} not recorded as ended: {}",
            account, e
        ));
    }
    deleted_now?;

    deleted.clock += 1;
    let clock = deleted.clock;
    PENDING_ROTATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&key);
    deleted.at.insert(key, clock);
    Ok(())
}

pub struct JottacloudProvider {
    config: JottacloudConfig,
    client: reqwest::Client,
    connected: bool,
    username: String,
    /// OAuth2 access token (SecretString for memory zeroization)
    access_token: SecretString,
    /// OAuth2 refresh token (SecretString for memory zeroization)
    refresh_token: SecretString,
    token_endpoint: String,
    token_expiry: Instant,
    /// Vault key the live refresh chain was loaded from, when it was not the
    /// key this provider is bound to. A rotation is written back to BOTH, so
    /// whichever client reads either key next finds the current value; see
    /// `refresh_persist_accounts`.
    refresh_source_account: Option<String>,
    /// Whether a rotation is written to `refresh_source_account` too, not
    /// only checked against its deletions: always for a chain loaded from
    /// that key; for a kept rotation loaded again from the profile's own key
    /// ([`Loaded::source`]), only while the source still held the chain
    /// handed out, since a different chain there is not this one's.
    refresh_source_written: bool,
    /// Whether the live chain began with a login of this connection, not a
    /// stored chain: its writes are the account's own sign-in, which the
    /// partition stamps (`store_signed_in_credential_for_user`), and a
    /// stored chain's rotations keep the stamp its key has.
    login_chain: bool,
    current_path: String,
    /// Server profile identifier owning the persisted refresh token. Empty
    /// when the caller has not bound a profile (legacy singleton key path).
    /// Issue #214.
    profile_id: String,
    /// The account whose refresh chain this provider reads and rotates.
    /// AeroCloud binds the account its connection began with
    /// (`set_credential_user`); any other caller is bound by `connect` to the
    /// account active when it begins ([`Self::bind_credential_owner`]), so a
    /// switch during the exchange can neither lend it another account's chain
    /// nor persist the rotated one into another account. `None` only before
    /// the first connection.
    credential_user: Option<i64>,
    /// The owner its pending rotations and the deletions it heeds are
    /// recorded under ([`chain_owner`] of `credential_user`), read with the
    /// binding, before any exchange. `None` before the first connection:
    /// nothing is filed then.
    rotation_owner: Option<Option<i64>>,
    /// The [`DELETED_CHAINS`] clock when this connection began: a key deleted
    /// later is not written back. 0 until then: it is read only once
    /// `rotation_owner` is set, and the connection that sets that
    /// (`try_connect_with_refresh`, `begin_login_chain`) sets this first, off
    /// the async worker, since the clock's lock is held across vault writes.
    chain_since: u64,
    /// The key the live chain was loaded from, and the [`DELETED_CHAINS`]
    /// clock it was read with ([`Loaded::clock`]): that key's deletions in
    /// this process are counted from its load, not from `chain_since`, as its
    /// deletions by other processes are counted from the count it was read
    /// with.
    loaded_since: Option<(String, u64)>,
    /// The refresh token this connection last read from or wrote to each
    /// key (empty for an empty key). A key found holding another one was
    /// written from outside since (an import, a restore): a rotation does
    /// not write over it.
    stored_tokens: std::sync::Mutex<HashMap<String, zeroize::Zeroizing<String>>>,
    /// How many times each key had been deleted, by any process, when this
    /// connection began ([`PENDING_GEN`]); a key whose count could not be
    /// read has none.
    chain_generations: std::sync::Mutex<HashMap<String, u64>>,
    /// The refresh token the last exchange consumed (`None` for a login): a
    /// rotation pending for a key is replaced only by the chain that
    /// continues it, never by another connection's.
    consumed: std::sync::Mutex<Option<zeroize::Zeroizing<String>>>,
    /// The JFS base of a local double, in tests.
    #[cfg(test)]
    jfs_base_override: Option<String>,
    /// The upload base of a local double, in tests.
    #[cfg(test)]
    upload_base_override: Option<String>,
}

impl JottacloudProvider {
    /// Build the provider and its HTTP client, with the limits of [`crate::providers::http_limits`].
    /// Nothing is sent until the first request.
    pub fn new(config: JottacloudConfig) -> Self {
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
            username: String::new(),
            access_token: SecretString::from(String::new()),
            refresh_token: SecretString::from(String::new()),
            token_endpoint: String::new(),
            token_expiry: Instant::now(),
            refresh_source_account: None,
            refresh_source_written: false,
            login_chain: false,
            stored_tokens: Default::default(),
            chain_generations: Default::default(),
            consumed: Default::default(),
            current_path: "/".to_string(),
            profile_id: String::new(),
            credential_user: None,
            rotation_owner: None,
            chain_since: 0,
            loaded_since: None,
            #[cfg(test)]
            jfs_base_override: None,
            #[cfg(test)]
            upload_base_override: None,
        }
    }

    /// `UPLOAD_BASE`, pointed at a local double in tests.
    fn upload_base(&self) -> &str {
        #[cfg(test)]
        if let Some(base) = &self.upload_base_override {
            return base;
        }
        UPLOAD_BASE
    }

    /// `JFS_BASE`, pointed at a local double in tests.
    fn jfs_base(&self) -> &str {
        #[cfg(test)]
        if let Some(base) = &self.jfs_base_override {
            return base;
        }
        JFS_BASE
    }

    /// Read and persist the refresh chain for the account `user` whichever is
    /// active (see `credential_user`).
    pub fn set_credential_user(&mut self, user: Option<i64>) {
        self.credential_user = user;
    }

    /// Bind an unbound provider to the account active now, before any token
    /// exchange: the chain is read for it and its rotation written to it.
    /// Decided after the exchange, a lookup that failed lost the successor
    /// Jotta had already issued (the stored chain is consumed by then), and
    /// one that answered after a switch sent it to the other account. A
    /// failed lookup is an error here, before anything is sent; no account
    /// at all is the legacy stores (`LEGACY_ONLY_ACCOUNT`). The owner its
    /// rotations are filed under is read here too, for the same reason.
    fn bind_credential_owner(&mut self) -> Result<(), ProviderError> {
        crate::credential_store::expect_off_worker("bind_credential_owner");
        let unreadable = |e: String| {
            ProviderError::ConnectionFailed(format!(
                "jottacloud: the active account could not be read: {e}"
            ))
        };
        if self.credential_user.is_none() {
            let owner = crate::user_partitions::active_user_id_for_write().map_err(unreadable)?;
            self.credential_user =
                Some(owner.unwrap_or(crate::user_partitions::LEGACY_ONLY_ACCOUNT));
        }
        if self.rotation_owner.is_none() {
            self.rotation_owner = Some(chain_owner(self.credential_user).map_err(unreadable)?);
        }
        Ok(())
    }

    /// Bind this provider to a server profile so the persisted Jotta refresh
    /// token is stored under `jottacloud_refresh_<profile_id>` instead of the
    /// legacy singleton key. Issue #214.
    pub fn with_profile_id(mut self, profile_id: impl Into<String>) -> Self {
        self.profile_id = profile_id.into();
        self
    }

    /// Vault key for the Jottacloud refresh token bound to this provider's
    /// profile (legacy singleton when `profile_id` is empty). Issue #214.
    fn refresh_token_account(&self) -> String {
        if self.profile_id.is_empty() {
            "jottacloud_refresh".to_string()
        } else {
            format!("jottacloud_refresh_{}", self.profile_id)
        }
    }

    /// Every vault key that may hold a live refresh chain for this profile,
    /// most specific first. A station can carry TWO chains for one profile:
    /// the per-profile key written by a bound provider (the GUI) and the
    /// legacy singleton written by an unbound one (the CLI up to v4.1.8).
    /// Jotta rotates each independently, so one can be refused while the
    /// other still works; a refusal on the first must try the second before
    /// falling through to the one-shot login token, which is usually spent.
    /// Measured 2026-09-01: per-profile refused with `invalid_grant`, the
    /// singleton accepted, and the fallthrough reported the login token as
    /// "expired or already used" on a station that could still connect.
    fn refresh_chain_candidates(profile_id: &str) -> Vec<String> {
        if profile_id.is_empty() {
            vec!["jottacloud_refresh".to_string()]
        } else {
            vec![
                format!("jottacloud_refresh_{}", profile_id),
                "jottacloud_refresh".to_string(),
            ]
        }
    }

    /// Keys a rotated token is written to: the provider's own key, plus the
    /// key the chain was loaded from when that was a different one. Writing
    /// only the own key would leave the source key holding a consumed token,
    /// and the next client reading it (an older CLI on the singleton) would
    /// fall through to the spent login token. Both keys, one chain.
    fn refresh_persist_accounts(profile_id: &str, source: Option<&str>) -> Vec<String> {
        let own = if profile_id.is_empty() {
            "jottacloud_refresh".to_string()
        } else {
            format!("jottacloud_refresh_{}", profile_id)
        };
        let mut out = vec![own.clone()];
        if let Some(src) = source {
            if src != own {
                out.push(src.to_string());
            }
        }
        out
    }

    // ─── Auth Helpers ───────────────────────────────────────────────────

    fn decode_login_token(token_str: &str) -> Result<LoginToken, ProviderError> {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(token_str.trim())
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(token_str.trim()))
            .map_err(|e| {
                ProviderError::AuthenticationFailed(format!(
                    "Invalid login token (Base64 decode failed): {}",
                    e
                ))
            })?;
        let token: LoginToken = serde_json::from_slice(&decoded).map_err(|e| {
            ProviderError::AuthenticationFailed(format!(
                "Invalid login token (JSON parse failed): {}",
                e
            ))
        })?;
        if token.username.as_ref().is_none_or(|u| u.is_empty()) {
            return Err(ProviderError::AuthenticationFailed(
                "Login token missing username".to_string(),
            ));
        }
        if token.auth_token.as_ref().is_none_or(|t| t.is_empty()) {
            return Err(ProviderError::AuthenticationFailed(
                "Login token missing auth_token".to_string(),
            ));
        }
        if token.well_known_link.as_ref().is_none_or(|l| l.is_empty()) {
            return Err(ProviderError::AuthenticationFailed(
                "Login token missing wellKnownLink".to_string(),
            ));
        }
        Ok(token)
    }

    async fn discover_oidc(&self, well_known_url: &str) -> Result<String, ProviderError> {
        #[cfg(test)]
        tests::DISCOVERIES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Validate URL scheme
        if !well_known_url.starts_with("https://") {
            return Err(ProviderError::AuthenticationFailed(
                "OIDC well-known URL must use HTTPS".to_string(),
            ));
        }
        let resp = self
            .client
            .get(well_known_url)
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::AuthenticationFailed(format!("OIDC discovery failed: {}", e))
            })?;
        if !resp.status().is_success() {
            return Err(ProviderError::AuthenticationFailed(format!(
                "OIDC discovery returned {}",
                resp.status()
            )));
        }
        let config: OidcConfig = resp.json().await.map_http_err(|e| {
            ProviderError::AuthenticationFailed(format!("OIDC config parse failed: {}", e))
        })?;
        config.token_endpoint.ok_or_else(|| {
            ProviderError::AuthenticationFailed("OIDC config missing token_endpoint".to_string())
        })
    }

    async fn exchange_token(
        &self,
        token_endpoint: &str,
        username: &str,
        auth_token: &str,
    ) -> Result<TokenResponse, ProviderError> {
        let form_body = format!(
            "grant_type=password&username={}&password={}&scope={}&client_id=jottacli",
            urlencoding::encode(username),
            urlencoding::encode(auth_token),
            urlencoding::encode("openid offline_access"),
        );
        let resp = self
            .client
            .post(token_endpoint)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form_body)
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::AuthenticationFailed(format!("Token exchange failed: {}", e))
            })?;
        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(token_exchange_refusal(&body));
        }
        let token_resp: TokenResponse = resp.json().await.map_http_err(|e| {
            ProviderError::AuthenticationFailed(format!("Token response parse failed: {}", e))
        })?;
        if token_resp.access_token.is_none() {
            return Err(ProviderError::AuthenticationFailed(
                "Token exchange returned no access_token".to_string(),
            ));
        }
        Ok(token_resp)
    }

    async fn refresh_if_needed(&mut self) -> Result<(), ProviderError> {
        // Refresh 60 seconds before expiry
        if Instant::now() < self.token_expiry - std::time::Duration::from_secs(60) {
            return Ok(());
        }
        if self.refresh_token.expose_secret().is_empty() || self.token_endpoint.is_empty() {
            return Err(ProviderError::AuthenticationFailed(
                "Cannot refresh: no refresh token available".to_string(),
            ));
        }
        jotta_log("Refreshing access token");
        // RFC 6749 §6 `grant_type=refresh_token` (lowercase). The prior
        // "Jottacloud quirk: uppercase REFRESH_TOKEN" is no longer
        // accepted by Jotta's OIDC server: the endpoint now returns
        // `unsupported_grant_type` for the uppercase form, which forced
        // every second invocation to fall back to the single-use login
        // token (J1 finding part 2).
        *self.consumed.lock().unwrap_or_else(|e| e.into_inner()) = Some(zeroize::Zeroizing::new(
            self.refresh_token.expose_secret().to_string(),
        ));
        let form_body = format!(
            "grant_type=refresh_token&refresh_token={}&client_id=jottacli",
            urlencoding::encode(self.refresh_token.expose_secret()),
        );
        let resp = self
            .client
            .post(&self.token_endpoint)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form_body)
            .send()
            .await
            .map_http_err(|e| {
                ProviderError::AuthenticationFailed(format!("Token refresh failed: {}", e))
            })?;
        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::AuthenticationFailed(format!(
                "Token refresh failed: {}",
                sanitize_api_error(&body)
            )));
        }
        let token_resp: TokenResponse = resp.json().await.map_http_err(|e| {
            ProviderError::AuthenticationFailed(format!("Refresh response parse failed: {}", e))
        })?;
        if let Some(ref at) = token_resp.access_token {
            self.access_token = SecretString::from(at.clone());
        }
        let mut rt_rotated = false;
        if let Some(ref rt) = token_resp.refresh_token {
            if rt != self.refresh_token.expose_secret() {
                rt_rotated = true;
            }
            self.refresh_token = SecretString::from(rt.clone());
        }
        let expires_in = token_resp.expires_in.unwrap_or(3600);
        self.token_expiry = Instant::now() + std::time::Duration::from_secs(expires_in);
        // Re-persist if refresh token was rotated by the server
        if rt_rotated {
            self.persist_refresh_token();
        }
        jotta_log("Access token refreshed");
        Ok(())
    }

    fn auth_header(&self) -> HeaderValue {
        HeaderValue::from_str(&format!("Bearer {}", self.access_token.expose_secret()))
            .unwrap_or_else(|_| HeaderValue::from_static(""))
    }

    // ─── Token Persistence ───────────────────────────────────────────────

    /// Persist the rotated chain, so a reconnection needs no new single-use
    /// login token. Off the async worker (see
    /// [`crate::credential_store::off_async_worker`]), checks included: they
    /// read the partition database, and the writes may wait on the vault.
    fn persist_refresh_token(&self) {
        crate::credential_store::off_async_worker(|| self.persist_refresh_token_now());
    }

    /// The body of [`Self::persist_refresh_token`].
    fn persist_refresh_token_now(&self) {
        crate::credential_store::expect_off_worker("persist_refresh_token_now");
        let Some(owner) = self.rotation_owner else {
            jotta_log("Refresh token not persisted: no connection began");
            return;
        };
        // Held through the writes: see `delete_refresh_chain`.
        let deleted = DELETED_CHAINS.lock().unwrap_or_else(|e| e.into_inner());
        let source = self.refresh_source_account.as_deref();
        // Each key's deletions, by this process (the clock) or another (the
        // counts this connection began with): see [`DeletionState`]. A chain
        // loaded from a key deleted since is the authorization that delete
        // removed: it is written to no key, its own included, and nothing is
        // kept. A key deleted since is neither written nor kept. A key whose
        // deletion runs, or whose count cannot be read, is not written, and
        // its rotation is kept, on the counts its connection began with, for
        // a load that can check them; while the source's is so, no key is
        // written and every rotation is kept that way. Jotta has consumed the
        // stored chain: dropping one only because a deletion was not over yet
        // (it may fail) or a count could not be read would lose the only
        // live chain.
        let generations = self
            .chain_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let state = |account: &str| {
            let since = match &self.loaded_since {
                Some((loaded, clock)) if loaded == account => *clock,
                _ => self.chain_since,
            };
            if deleted.deleted_since(owner, account, since) {
                DeletionState::Moved
            } else {
                deletion_state(owner, account, generations.get(account).copied())
            }
        };
        let candidates = Self::refresh_persist_accounts(
            &self.profile_id,
            source.filter(|_| self.refresh_source_written),
        );
        let source_state = source.map(state);
        if source_state == Some(DeletionState::Moved) {
            jotta_log(
                "Refresh token not persisted: the key it was loaded from was deleted meanwhile",
            );
            self.forget_consumed_rotations(owner, &candidates);
            return;
        }
        let mut accounts = Vec::new();
        for account in candidates {
            match state(&account) {
                DeletionState::Moved => {
                    jotta_log(&format!(
                        "Refresh token not kept for {}: the key was deleted meanwhile",
                        account
                    ));
                    self.forget_consumed_rotations(owner, std::slice::from_ref(&account));
                }
                now => accounts.push((account, now)),
            }
        }
        if accounts.is_empty() {
            jotta_log("Refresh token not persisted: its stored chain was deleted meanwhile");
            return;
        }
        let checked: Vec<String> = accounts
            .iter()
            .filter(|(_, now)| {
                *now == DeletionState::Unchanged && source_state != Some(DeletionState::Unsettled)
            })
            .map(|(account, _)| account.clone())
            .collect();
        let accounts: Vec<String> = accounts.into_iter().map(|(account, _)| account).collect();
        // A key another connection's rotation is pending for is not written:
        // that rotation is the key's live chain, filed on what the key holds,
        // and a write would leave it on a base the key no longer holds. The
        // filings are serialized by `DELETED_CHAINS`, held here.
        let checked: Vec<String> = {
            let pending = PENDING_ROTATIONS.lock().unwrap_or_else(|e| e.into_inner());
            checked
                .into_iter()
                .filter(|account| {
                    pending.get(&(owner, account.clone())).is_none_or(|filed| {
                        self.continues(&stored_refresh_token(Some(filed.as_str())))
                    })
                })
                .collect()
        };

        let outcome = self.write_rotation(&checked);
        // Read again for every key left unwritten, before the lock of the
        // kept rotations is taken (no read of the database happens under it):
        // a deletion that began since the checks above (the write's own check
        // stopped it for one, or it began right after the write) drops the
        // rotation once it completed, and keeps it while it runs, as above.
        let source_after = source.map(state);
        let after: HashMap<&str, DeletionState> = accounts
            .iter()
            .filter(|account| {
                !outcome.written.contains(account) && !outcome.replaced.contains(account)
            })
            .map(|account| (account.as_str(), state(account)))
            .collect();
        let mut pending = PENDING_ROTATIONS.lock().unwrap_or_else(|e| e.into_inner());
        let known = self.stored_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let generations = self
            .chain_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let consumed = self.consumed.lock().unwrap_or_else(|e| e.into_inner());
        let own_token = self.refresh_token.expose_secret();
        // [`Self::continues`], with `consumed` held.
        let continues = |filed: &str| {
            let filed_token = stored_refresh_token(Some(filed));
            filed_token == own_token || consumed.as_ref().is_some_and(|c| c.as_str() == filed_token)
        };
        for account in &accounts {
            let key = (owner, account.clone());
            // Per key: a key left unwritten still holds the chain Jotta
            // consumed, whatever happened to the others.
            if outcome.written.contains(&key.1) {
                // Only this chain's own rotation is done with: a key with
                // another's pending is not written (above).
                if pending
                    .get(&key)
                    .is_some_and(|filed| continues(filed.as_str()))
                {
                    pending.remove(&key);
                }
                continue;
            }
            if outcome.replaced.contains(&key.1) {
                // Holding a chain written from outside since, which wins:
                // nothing is filed for this connection. A rotation pending
                // there may be the newer chain's own; the next load drops it
                // when the key no longer holds its base.
                continue;
            }
            // Deleted since the checks, or its source was: the rotation is
            // the authorization the delete removed, and so is the one this
            // chain consumed, if it was kept there.
            if source_after == Some(DeletionState::Moved)
                || after.get(key.1.as_str()) == Some(&DeletionState::Moved)
            {
                jotta_log(&format!(
                    "Refresh token not kept for {}: the key was deleted meanwhile",
                    key.1
                ));
                if pending
                    .get(&key)
                    .is_some_and(|filed| continues(filed.as_str()))
                {
                    pending.remove(&key);
                }
                continue;
            }
            // A rotation pending there that this chain does not continue is
            // another connection's live chain: it is not written over.
            if let Some(filed) = pending.get(&key) {
                if !continues(filed.as_str()) {
                    jotta_log(&format!(
                        "Refresh token not kept for {}: another connection's rotation is pending there",
                        key.1
                    ));
                    continue;
                }
            }
            // Jotta has consumed the stored chain: the rotated one is the
            // only one left. Kept for its account (never another's) until a
            // later exchange persists the chain it rotates to, with the token
            // its key holds meanwhile: what was read now, or else the base of
            // the pending rotation this chain continues (a follower whose
            // key still holds the predecessor names it, not the primary's
            // newer token), or else what this connection knew, or else what
            // an earlier rotation recorded.
            let base = outcome
                .read
                .get(&key.1)
                .map(|t| t.to_string())
                .or_else(|| {
                    pending.get(&key).and_then(|json| {
                        serde_json::from_str::<serde_json::Value>(json)
                            .ok()
                            .and_then(|v| v[PENDING_BASE].as_str().map(str::to_string))
                    })
                })
                .or_else(|| known.get(&key.1).map(|t| t.to_string()));
            // A rotation is kept only with the counts it is checked against
            // when it is handed out. Every key an exchange may write has one
            // (its connection stops before the exchange otherwise), so this
            // is only a guard.
            let source = source.filter(|source| *source != key.1);
            let (Some(generation), Some(source_generation)) = (
                generations.get(&key.1),
                source.map_or(Some(None), |source| generations.get(source).map(Some)),
            ) else {
                jotta_log(&format!(
                    "Refresh token not kept for {}: a deletion count it depends on is unknown",
                    key.1
                ));
                continue;
            };
            let mut chain: serde_json::Value =
                serde_json::from_str(&self.chain_json()).unwrap_or_default();
            if let Some(base) = base {
                chain[PENDING_BASE] = serde_json::Value::String(base);
            }
            let mut consumed_tokens = pending
                .get(&key)
                .and_then(|json| serde_json::from_str::<serde_json::Value>(json.as_str()).ok())
                .map(|old| consumed_tokens_of(&old))
                .unwrap_or_default();
            if let Some(consumed) = consumed.as_ref() {
                let token = consumed.as_str().to_string();
                if !token.is_empty() && !consumed_tokens.iter().any(|kept| kept == &token) {
                    consumed_tokens.push(token);
                }
            }
            if !consumed_tokens.is_empty() {
                chain[PENDING_CONSUMED] = serde_json::Value::Array(
                    consumed_tokens
                        .into_iter()
                        .map(serde_json::Value::String)
                        .collect(),
                );
            }
            chain[PENDING_GEN] = (*generation).into();
            if let (Some(source), Some(source_generation)) = (source, source_generation) {
                chain[PENDING_SOURCE] = source.into();
                chain[PENDING_SOURCE_GEN] = (*source_generation).into();
            }
            pending.insert(key, zeroize::Zeroizing::new(chain.to_string()));
        }
    }

    /// Drop the rotations kept for `accounts` of `owner` that this
    /// connection's chain continues: Jotta consumed them, and the key they
    /// were kept for was deleted.
    fn forget_consumed_rotations(&self, owner: Option<i64>, accounts: &[String]) {
        let mut pending = PENDING_ROTATIONS.lock().unwrap_or_else(|e| e.into_inner());
        for account in accounts {
            let key = (owner, account.clone());
            if pending
                .get(&key)
                .is_some_and(|filed| self.continues(&stored_refresh_token(Some(filed.as_str()))))
            {
                pending.remove(&key);
            }
        }
    }

    /// Whether `filed`, the refresh token of a rotation pending for a key, is
    /// this connection's chain: the one its last exchange consumed, or the one
    /// it holds now.
    fn continues(&self, filed: &str) -> bool {
        filed == self.refresh_token.expose_secret()
            || self
                .consumed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|consumed| consumed.as_str() == filed)
    }

    /// The live chain as it is persisted.
    fn chain_json(&self) -> String {
        serde_json::json!({
            "refresh_token": self.refresh_token.expose_secret(),
            "token_endpoint": self.token_endpoint,
            "username": self.username,
        })
        .to_string()
    }

    /// Write the rotated chain to `accounts`: which keys got every copy, which
    /// were left alone because they hold a chain written from outside since
    /// this connection last read or wrote them, and what each key held when
    /// it was read before the write.
    fn write_rotation(&self, accounts: &[String]) -> PersistOutcome {
        let data = serde_json::json!({
            "refresh_token": self.refresh_token.expose_secret(),
            "token_endpoint": self.token_endpoint,
            "username": self.username,
        });
        let json = data.to_string();
        // Another user's chain stays in its partition only: the shared vault
        // and its singleton belong to the legacy owner.
        let private_user = match crate::user_partitions::private_token_user(
            self.credential_user,
            "jottacloud_refresh",
        ) {
            Ok(user) => user,
            Err(e) => {
                jotta_log(&format!("Refresh token not persisted: {}", e));
                return PersistOutcome::default();
            }
        };
        // The keys this chain may be written to. A private chain is never
        // written to the singleton: that key is left unwritten, so its
        // rotation stays pending for this process.
        let writable: Vec<&String> = accounts
            .iter()
            .filter(|account| private_user.is_none() || account.as_str() != "jottacloud_refresh")
            .collect();
        let new_token = self.refresh_token.expose_secret().to_string();
        let owner = self.rotation_owner.flatten();
        let generations = self
            .chain_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut outcome = PersistOutcome::default();
        let mut write_missing = |store: &crate::credential_store::CredentialStore| {
            for account in &writable {
                if outcome.written.contains(account)
                    || outcome.replaced.contains(account)
                    || outcome.deleted.contains(account)
                    || outcome.unfollowed.contains(account)
                {
                    continue;
                }
                // The counts this key and the one the chain was loaded from
                // began with, checked again in the write's own transaction: a
                // deletion that began since the checks before it stops it.
                let unmoved: Vec<(&str, u64)> = std::iter::once(account.as_str())
                    .chain(
                        self.refresh_source_account
                            .as_deref()
                            .filter(|source| *source != account.as_str()),
                    )
                    .filter_map(|key| generations.get(key).map(|g| (key, *g)))
                    .collect();
                // What the key holds now, read as `load_refresh_chain` reads it.
                let Some((now, raw, withheld)) =
                    Self::stored_chain_now(store, self.credential_user, account)
                else {
                    // Nothing to compare with: not written, as a load hands
                    // out nothing while the read is refused.
                    jotta_log(&format!(
                        "Refresh token not written to {}: the key could not be read",
                        account
                    ));
                    continue;
                };
                {
                    let known = self.stored_tokens.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(baseline) = known.get(*account) else {
                        // What it held when this connection began is unknown
                        // (that read was refused): a chain imported before
                        // the read above cannot be told from the one Jotta
                        // consumed, so the key is not written. The rotation
                        // stays pending for this process.
                        jotta_log(&format!(
                            "Refresh token not written to {}: what the key held when this connection began is unknown",
                            account
                        ));
                        continue;
                    };
                    if withheld && !self.login_chain {
                        // A row its reader withholds is not a chain written
                        // since: nothing was replaced, and a refresh, which
                        // began on another copy, does not write over it. The
                        // rotation stays pending; a sign-in writes its own
                        // chain over the row (`replace_owner_aware_if_unchanged`).
                        jotta_log(&format!(
                            "Refresh token not written to {}: the key's row is withheld until the alignment; the rotation stays pending",
                            account
                        ));
                        continue;
                    }
                    let replaced = !withheld && baseline.as_str() != now && now != new_token;
                    if replaced {
                        // Written from outside since (an import, a restore):
                        // that chain wins, and is not written over. What
                        // this connection knows stays as it was, so its later
                        // rotations leave the key alone too.
                        jotta_log(&format!(
                            "Refresh token not written to {}: the key holds a chain written since this connection read it",
                            account
                        ));
                        outcome.replaced.push((*account).clone());
                        continue;
                    }
                }
                outcome
                    .read
                    .insert((*account).clone(), zeroize::Zeroizing::new(now.clone()));
                #[cfg(test)]
                tests::before_rotation_write(account);
                // A copy an earlier rotation of this chain left behind (it did
                // not follow) holds the base of the rotation this connection
                // filed for the key: the same chain, so it follows now.
                let lagging = PENDING_ROTATIONS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&(owner, (*account).clone()))
                    .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
                    .filter(|filed| {
                        filed["refresh_token"]
                            .as_str()
                            .is_some_and(|token| self.continues(token))
                    })
                    .and_then(|filed| filed[PENDING_BASE].as_str().map(str::to_string))
                    .filter(|base| !base.is_empty());
                // Written only while the copy read above is still there: an
                // import committed since is never written over. One copy, the
                // one every reader reads, so no write is left half done. A
                // copy rewritten since with the same refresh token (the same
                // chain, written again in another form) is the chain read
                // above: written over, on what it holds now.
                let mut expected = raw;
                let mut rereads = 0;
                let written = loop {
                    #[cfg(test)]
                    tests::before_each_attempt(account);
                    match crate::user_partitions::replace_owner_aware_if_unchanged(
                        store,
                        self.credential_user,
                        account,
                        "jottacloud_refresh",
                        expected.as_deref().map(|r| r.as_str()),
                        &json,
                        &|a, b| {
                            let token = stored_refresh_token(Some(a));
                            let other = stored_refresh_token(Some(b));
                            (!token.is_empty() && token == other)
                                || lagging.as_deref() == Some(other.as_str())
                        },
                        owner,
                        &unmoved,
                        self.login_chain,
                    ) {
                        Ok(false) => {
                            match Self::stored_chain_now(store, self.credential_user, account) {
                                // Withheld since the read above (a restore
                                // meanwhile set the wait): nothing replaced it,
                                // and the refresh does not write over it, as
                                // the check before the write. Left unwritten,
                                // so the rotation stays pending.
                                Some((_, _, true)) if !self.login_chain => {
                                    break Err("the key's row is withheld until the alignment; the rotation stays pending".to_string());
                                }
                                // Still the chain read above, in other bytes.
                                Some((token, again, _)) if token == now => {
                                    if rereads == 3 {
                                        // Rewritten at every attempt: not a
                                        // replacement, so the rotation is
                                        // kept, and the key is not written.
                                        break Err("the key kept being rewritten".to_string());
                                    }
                                    rereads += 1;
                                    expected = again;
                                }
                                Some(_) => break Ok(false),
                                None => break Err("the key could not be read again".to_string()),
                            }
                        }
                        other => break other,
                    }
                };

                match written {
                    Ok(true) => {
                        #[cfg(test)]
                        chain_tests::around_rotation_write(
                            chain_tests::Around::AfterWrite,
                            account,
                        );
                        self.stored_tokens
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(
                                (*account).clone(),
                                zeroize::Zeroizing::new(new_token.clone()),
                            );
                        outcome.written.push((*account).clone());
                    }
                    Ok(false) => {
                        jotta_log(&format!(
                            "Refresh token not written to {}: the key changed after this connection read it",
                            account
                        ));
                        outcome.replaced.push((*account).clone());
                    }
                    Err(e) if e == crate::user_partitions::COPY_NOT_FOLLOWED => {
                        // This copy holds the new chain, the other one the
                        // chain Jotta consumed: this connection knows the key
                        // holds the new one, and the rotation stays pending,
                        // on the consumed chain as its base, for the other
                        // copy's reader. Its next rotation brings that copy
                        // along (`lagging` above).
                        jotta_log(&format!("Refresh token written to {}: {}", account, e));
                        // The copy left behind holds what it held before the
                        // first rotation of this chain it did not follow
                        // (`lagging`), not the written copy's value before
                        // this write: that is the base the rotation stays
                        // pending on, which its reader's load checks.
                        if let Some(lagging) = &lagging {
                            outcome.read.insert(
                                (*account).clone(),
                                zeroize::Zeroizing::new(lagging.clone()),
                            );
                        }
                        self.stored_tokens
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(
                                (*account).clone(),
                                zeroize::Zeroizing::new(new_token.clone()),
                            );
                        outcome.unfollowed.push((*account).clone());
                    }
                    Err(e) if e == crate::user_partitions::CHAIN_DELETED => {
                        jotta_log(&format!("Refresh token not written to {}: {}", account, e));
                        outcome.deleted.push((*account).clone());
                    }
                    Err(e) => {
                        jotta_log(&format!("Refresh token not written to {}: {}", account, e))
                    }
                }
            }
            outcome.written.len()
                + outcome.replaced.len()
                + outcome.deleted.len()
                + outcome.unfollowed.len()
                == writable.len()
        };
        if let Some(store) = crate::credential_store::CredentialStore::from_cache() {
            if write_missing(&store) {
                jotta_log(&format!(
                    "Refresh token persisted to vault ({} key(s))",
                    outcome.written.len()
                ));
                return outcome;
            }
        }
        // Try auto-init vault. Also a second attempt after a failed write: Jotta has
        // already rotated the chain, and the old one in the vault is of no use.
        if crate::credential_store::CredentialStore::init().is_ok() {
            if let Some(store) = crate::credential_store::CredentialStore::from_cache() {
                if write_missing(&store) {
                    jotta_log("Refresh token persisted to auto-initialized vault");
                    return outcome;
                }
            }
        }
        // Readers prefer the partition row: a stale one holds a rotated chain, so this
        // must not read as a success.
        jotta_log("Refresh token NOT fully persisted: the vault or the partition refused it");
        outcome
    }

    /// The refresh token `account` holds for `user` (the bound account, `None`
    /// the active one), read owner-aware as [`Self::load_refresh_chain`] reads
    /// it: empty for no key, `None` when the read is refused.
    fn stored_token_now(
        store: &crate::credential_store::CredentialStore,
        user: Option<i64>,
        account: &str,
    ) -> Option<String> {
        Self::stored_chain_now(store, user, account).map(|(token, _, _)| token)
    }

    /// [`Self::stored_token_now`] with the stored copy as read (`None`: no
    /// copy), for a write that must find it unchanged, and whether a row is
    /// there that its reader withholds (it reads as no copy: an earlier
    /// migration's copy of another account's chain, until the alignment).
    fn stored_chain_now(
        store: &crate::credential_store::CredentialStore,
        user: Option<i64>,
        account: &str,
    ) -> Option<(String, Option<zeroize::Zeroizing<String>>, bool)> {
        use crate::user_partitions::CheckedRow;
        crate::credential_store::expect_off_worker("stored_chain_now");
        #[cfg(test)]
        if tests::READ_REFUSED.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let (json, withheld) =
            match crate::user_partitions::resolve_owner_aware_checked(store, user, account).ok()? {
                CheckedRow::Value(json) => (Some(json), false),
                CheckedRow::Absent => (None, false),
                CheckedRow::Withheld => (None, true),
            };
        Some((
            stored_refresh_token(json.as_deref().map(|j| j.as_str())),
            json,
            withheld,
        ))
    }

    /// Read one refresh chain: the active user's partition, falling back to the
    /// shared vault only for the legacy owner (owner-aware).
    /// `user`: the bound account (see `credential_user`), `None` the active one.
    /// A rotation this process could not persist (`PENDING_ROTATIONS`) is
    /// that account's live chain, ahead of the stored one Jotta consumed;
    /// `owner` is the one it is filed under (see `rotation_owner`), unless the
    /// key was written from outside since it was filed ([`PENDING_BASE`]).
    /// Also gives the refresh token the key holds (empty for none).
    fn load_refresh_chain(
        user: Option<i64>,
        owner: Option<Option<i64>>,
        account: &str,
    ) -> LoadedChain {
        crate::credential_store::expect_off_worker("load_refresh_chain");
        // An owner that was never read reads nothing: the stored chain may be
        // the one a pending rotation replaced, which Jotta has consumed.
        let Some(owner) = owner else {
            return LoadedChain::Nothing(None);
        };
        let read_pending = || {
            PENDING_ROTATIONS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(owner, account.to_string()))
                .cloned()
        };
        // A key that cannot be read while a rotation is kept for it is
        // withheld, not nothing: the rotation is the key's live chain, and the
        // login token must not be spent in its place.
        let unreadable = |pending: bool, why: &str| {
            if pending {
                LoadedChain::Withheld(format!("{account} {why}"))
            } else {
                LoadedChain::Nothing(None)
            }
        };
        let Some(store) = crate::credential_store::CredentialStore::from_cache() else {
            return unreadable(read_pending().is_some(), "is in a vault that is not open");
        };
        // The owner-aware read checks the account first (it exists, it is
        // unlocked): a pending rotation is that account's secret too, and is
        // not handed out while the read is refused. It stays for later.
        let read_stored = || match user {
            Some(user) => crate::user_partitions::resolve_credential_for_user_owner_aware(
                &store, user, account,
            ),
            None => crate::user_partitions::resolve_active_credential_owner_aware(&store, account),
        };
        // One state of the key, its pending rotation and its deletions: read
        // again until the rotation and the count are the same before and
        // after the key is read, so neither changed in between. A deletion
        // that completed while the key was read is not paired with the chain
        // it removed, and a rotation filed meanwhile is read with the key as
        // it is now. A state that keeps changing is not handed out.
        let counts = || crate::user_partitions::chain_deletions(&store, owner, account);
        let mut snapshot = None;
        for _ in 0..4 {
            // This process's deletions too: a delete of the key that ran
            // while it was read is not paired with what it read.
            let clock = deletion_clock();
            let pending = read_pending();
            #[cfg(test)]
            tests::after_pending_read(owner, account);
            let before = counts();
            let Ok(stored) = read_stored() else {
                return unreadable(pending.is_some(), "could not be read");
            };
            #[cfg(test)]
            chain_tests::after_stored_read(owner, account);
            let after = counts();
            let same_pending =
                read_pending().as_ref().map(|p| p.as_str()) == pending.as_ref().map(|p| p.as_str());
            if same_pending
                && before.as_ref().ok() == after.as_ref().ok()
                && deletion_clock() == clock
            {
                snapshot = Some((pending, stored, after, clock));
                break;
            }
        }
        let Some((pending, stored, counted, clock)) = snapshot else {
            jotta_log(&format!(
                "Refresh chain of {} not loaded: it kept changing while it was read",
                account
            ));
            return LoadedChain::Busy;
        };
        let generation = counted.as_ref().ok().map(|count| count.generation);
        let stored_key = chain_signin_key(stored.as_deref().map(|j| j.as_str()));
        match Self::hand_out(&store, owner, account, pending, stored, counted) {
            // A chain is handed out only with a count that was read.
            Ok(Some((chain, stored_token, source))) => match generation {
                Some(generation) => LoadedChain::Chain(Loaded {
                    chain,
                    stored_token,
                    stored_key,
                    generation,
                    clock,
                    source,
                }),
                None => {
                    LoadedChain::Withheld(format!("the deletions of {account} are not readable"))
                }
            },
            Ok(None) => LoadedChain::Nothing(Some(stored_key)),
            Err(reason) => {
                jotta_log(&format!(
                    "Refresh chain of {} withheld: {}",
                    account, reason
                ));
                LoadedChain::Withheld(reason)
            }
        }
    }

    /// What [`Self::load_refresh_chain`] hands out of one state it read:
    /// `pending` and `stored` with `counted`, the deletions of `account` read
    /// before and after them. `Err` is a chain withheld, for the reason
    /// given: neither it nor anything in its place is to be exchanged.
    fn hand_out(
        store: &crate::credential_store::CredentialStore,
        owner: Option<i64>,
        account: &str,
        mut pending: Option<zeroize::Zeroizing<String>>,
        stored: Option<zeroize::Zeroizing<String>>,
        counted: Result<crate::user_partitions::ChainDeletions, String>,
    ) -> Result<Option<HandedOut>, String> {
        let parse = |json: String| -> Option<(String, String, String)> {
            let v: serde_json::Value = serde_json::from_str(&json).ok()?;
            let rt = v["refresh_token"].as_str()?.to_string();
            let te = v["token_endpoint"].as_str()?.to_string();
            let un = v["username"].as_str()?.to_string();
            if rt.is_empty() || te.is_empty() || un.is_empty() {
                None
            } else {
                Some((rt, te, un))
            }
        };
        let stored_token = stored_refresh_token(stored.as_deref().map(|j| j.as_str()));
        // The stored chain is handed out only while no deletion of its key
        // runs and that is known: a deletion that fails leaves it the key's
        // live chain, and one exchanged meanwhile would be consumed.
        let hand_stored = |stored: Option<zeroize::Zeroizing<String>>| {
            let Some(chain) = stored.and_then(|json| parse(json.to_string())) else {
                return Ok(None);
            };
            match &counted {
                Ok(count) if count.settled() => Ok(Some((chain, stored_token.clone(), None))),
                Ok(_) => Err(format!("a deletion of {account} is in progress")),
                Err(e) => Err(format!("the deletions of {account} are not readable: {e}")),
            }
        };
        // Whether the rotation still applies to the key comes first: a key
        // written from outside since it was filed holds a chain of its own,
        // which does not depend on the rotation's checks below (the key its
        // chain was loaded from included), and wins.
        if let Some(json) = pending.as_ref() {
            let filed: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
            let base = filed[PENDING_BASE].as_str();
            // A rotation filed while what its key held was unknown cannot be
            // told from a chain written there since: the stored chain wins,
            // and the rotation stays for when the key holds none.
            if stored.is_some() && base.is_none() {
                return hand_stored(stored);
            }
            // A key with no chain is not a replacement: its delete drops the
            // rotation itself (`delete_refresh_chain`). Nor is a key that
            // holds the rotation's own chain: a copy that was written while
            // the other did not follow, whose reader still needs the rotation.
            let own_chain = stored_refresh_token(Some(json.as_str())) == stored_token;
            // A key still holding the token this rotation's exchange consumed
            // missed the write; it was not written from outside. The rotation
            // stays and is handed out: the stored token is already spent, and
            // handing it out would leave its reader with a dead chain while
            // the live one stays pending for another copy.
            let consumed_field = &filed[PENDING_CONSUMED];
            let consumed_predecessor = !stored_token.is_empty()
                && (consumed_field.as_str() == Some(stored_token.as_str())
                    || consumed_field.as_array().is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item.as_str() == Some(stored_token.as_str()))
                    }));
            if stored.is_some()
                && !own_chain
                && !consumed_predecessor
                && base.is_some_and(|base| base != stored_token)
            {
                // The key was written from outside since the rotation was
                // filed (an import, a restore): that chain wins, and the
                // rotation is dropped unless a newer one replaced it.
                let mut kept = PENDING_ROTATIONS.lock().unwrap_or_else(|e| e.into_inner());
                let key = (owner, account.to_string());
                if kept.get(&key).is_some_and(|p| p.as_str() == json.as_str()) {
                    kept.remove(&key);
                }
                return hand_stored(stored);
            }
        }
        // A rotation is handed out only while no deletion of its key has
        // completed since its connection began, none is in progress, and
        // that is known: one filed before the last completed deletion, by
        // any process, is the authorization it removed, and is dropped
        // (unless a newer one replaced it); one that cannot be checked now
        // (a deletion runs, or the count cannot be read) is withheld, kept
        // for later, and so is the key, since what it stores is the chain
        // that rotation consumed. One filed without its connection's count
        // could never be checked: none is filed so, and one is dropped.
        // The same holds for the key its chain was loaded from, when that
        // was another ([`PENDING_SOURCE`]): a deletion of either drops it.
        if let Some(json) = pending.as_ref() {
            let filed: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
            let mut checks = vec![(account.to_string(), filed[PENDING_GEN].as_u64())];
            if let Some(source) = filed[PENDING_SOURCE].as_str() {
                checks.push((source.to_string(), filed[PENDING_SOURCE_GEN].as_u64()));
            }
            let mut moved = false;
            let mut withheld = None;
            for (key, filed) in checks {
                let now = if key == account {
                    counted.clone()
                } else {
                    crate::user_partitions::chain_deletions(store, owner, &key)
                };
                match (filed, now) {
                    (None, _) => moved = true,
                    (Some(filed), Ok(now)) if now.generation != filed => moved = true,
                    (Some(_), Ok(now)) if now.settled() => {}
                    (Some(_), Err(e)) => {
                        withheld = Some(format!("the deletions of {key} are not readable: {e}"))
                    }
                    (Some(_), Ok(_)) => {
                        withheld = Some(format!("a deletion of {key} is in progress"))
                    }
                }
            }
            if moved {
                let mut kept = PENDING_ROTATIONS.lock().unwrap_or_else(|e| e.into_inner());
                let key = (owner, account.to_string());
                if kept.get(&key).is_some_and(|p| p.as_str() == json.as_str()) {
                    kept.remove(&key);
                }
                pending = None;
            } else if let Some(reason) = withheld {
                return Err(format!("its kept rotation is withheld: {reason}"));
            }
        }
        if let Some(json) = pending {
            if let Some(chain) = parse(json.to_string()) {
                let filed: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
                // Its deletion dependency goes with it: the key its chain
                // was loaded from, at the count the rotation was checked on.
                let source = filed[PENDING_SOURCE]
                    .as_str()
                    .zip(filed[PENDING_SOURCE_GEN].as_u64())
                    .map(|(source, generation)| (source.to_string(), generation));
                return Ok(Some((chain, stored_token, source)));
            }
        }
        hand_stored(stored)
    }

    /// Read how many times each key this connection may read or write had
    /// been deleted, by any process ([`PENDING_GEN`]).
    fn note_chain_generations(&self) {
        crate::credential_store::expect_off_worker("note_chain_generations");
        let mut generations = self
            .chain_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        generations.clear();
        let (Some(owner), Some(store)) = (
            self.rotation_owner,
            crate::credential_store::CredentialStore::from_cache(),
        ) else {
            return;
        };
        crate::user_partitions::settle_unended_chain_deletions(&store);
        for account in Self::refresh_chain_candidates(&self.profile_id) {
            match crate::user_partitions::chain_deletions(&store, owner, &account) {
                Ok(count) => {
                    generations.insert(account, count.generation);
                }
                Err(e) => jotta_log(&format!("Deletions of {} not read: {}", account, e)),
            }
        }
    }

    /// Whether this connection read the deletion count of every key in `keys`.
    fn knows_deletions_of(&self, keys: &[&str]) -> bool {
        let generations = self
            .chain_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        keys.iter().all(|key| generations.contains_key(*key))
    }

    /// A login starts a chain of its own, from no stored key: what the keys
    /// it writes hold now is read before the exchange (empty for an empty
    /// key), so a chain imported into one while the login is with Jotta is
    /// not written over. A login whose chain could not be written (no vault
    /// opens, the key cannot be read, its deletions cannot be read) is an
    /// error before the login token is sent: that token is single-use, and
    /// a session whose chain is kept nowhere cannot be resumed.
    fn begin_login_chain(&mut self) -> Result<(), ProviderError> {
        crate::credential_store::expect_off_worker("begin_login_chain");
        // The login's chain begins now, on this process's clock too: a key
        // deleted while the refresh before it was tried removed nothing of it.
        self.chain_since = deletion_clock();
        self.loaded_since = None;
        self.refresh_source_account = None;
        self.refresh_source_written = false;
        self.login_chain = true;
        *self.consumed.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let mut known = self.stored_tokens.lock().unwrap_or_else(|e| e.into_inner());
        known.clear();
        // The vault the rotation would initialize (`write_rotation`)
        // is initialized now, before the exchange, so its keys are read first.
        let store = crate::credential_store::CredentialStore::from_cache().or_else(|| {
            crate::credential_store::CredentialStore::init()
                .ok()
                .and_then(|_| crate::credential_store::CredentialStore::from_cache())
        });
        // Stopped before the login token is sent: this attempt does not spend
        // it, whatever became of it elsewhere.
        let Some(store) = store else {
            return Err(ProviderError::ConnectionFailed(
                NO_VAULT_FOR_LOGIN.to_string(),
            ));
        };
        for account in Self::refresh_persist_accounts(&self.profile_id, None) {
            if let Some(now) = Self::stored_token_now(&store, self.credential_user, &account) {
                known.insert(account, zeroize::Zeroizing::new(now));
            }
        }
        let own = self.refresh_token_account();
        let read = known.contains_key(&own);
        drop(known);
        if !read {
            return Err(ProviderError::ConnectionFailed(
                "jottacloud: the stored refresh chain could not be read, so the chain a login starts could not be saved; try again"
                    .to_string(),
            ));
        }
        // The login's chain begins now: a deletion before it removed nothing
        // of it, one after it does. A count not read is read again once;
        // without it the chain could be neither written nor kept for a load
        // to check.
        self.note_chain_generations();
        if !self.knows_deletions_of(&[&own]) {
            self.note_chain_generations();
        }
        if !self.knows_deletions_of(&[&own]) {
            return Err(ProviderError::ConnectionFailed(
                "jottacloud: the deletions of the refresh chain could not be read; try again"
                    .to_string(),
            ));
        }
        #[cfg(test)]
        chain_tests::after_login_note(&self.profile_id);
        // Nor while a deletion of its key runs, nor once one completed since
        // the count was noted: its chain could be neither written nor kept
        // beyond this process, and the login token is single-use. A retry
        // begins again, and reads the keys and their counts anew.
        let noted = self
            .chain_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&own)
            .copied();
        if let Some(owner) = self.rotation_owner {
            match deletion_state(owner, &own, noted) {
                DeletionState::Unchanged => {}
                DeletionState::Unsettled => return Err(ProviderError::ConnectionFailed(
                    "jottacloud: a deletion of the stored refresh chain is in progress; try again"
                        .to_string(),
                )),
                DeletionState::Moved => return Err(ProviderError::ConnectionFailed(
                    "jottacloud: a deletion of the stored refresh chain just completed; try again"
                        .to_string(),
                )),
            }
        }
        Ok(())
    }

    /// Try to connect using a persisted refresh token (no login token needed).
    async fn try_connect_with_refresh(&mut self) -> Result<bool, ProviderError> {
        crate::credential_store::off_async_worker(|| {
            self.bind_credential_owner()?;
            // The connection begins here; a login that follows begins again
            // (`begin_login_chain`). Off the worker: the clock's lock is held
            // across vault writes and deletions.
            self.chain_since = deletion_clock();
            self.loaded_since = None;
            self.note_chain_generations();
            Ok::<_, ProviderError>(())
        })?;
        #[cfg(test)]
        chain_tests::after_note(&self.profile_id);
        let own = self.refresh_token_account();
        // The candidates are tried again from the profile's key, once, when
        // that key changed after its own load (an import while the next key
        // was loaded): the chain written there is the profile's, and a
        // successor of another key's chain must not be written over it.
        let mut restarted = false;
        'select: loop {
            // The sign-in fields the profile's key held at its own load
            // (empty for none, `None` when it was not read).
            let mut own_seen: Option<String> = None;
            for account in Self::refresh_chain_candidates(&self.profile_id) {
                // Every key the exchange may write is checked against a deletion
                // count read before the chain: without one, a rotation could be
                // neither written nor checked later. Read again once, with the
                // chain again after it (a count read after the chain could miss a
                // deletion between the two); then the connection stops before the
                // exchange, and does not go on to the login token.
                let mut loaded = crate::credential_store::off_async_worker(|| {
                    Self::load_refresh_chain(self.credential_user, self.rotation_owner, &account)
                });
                if matches!(loaded, LoadedChain::Chain(..))
                    && !self.knows_deletions_of(&[&account, &own])
                {
                    crate::credential_store::off_async_worker(|| self.note_chain_generations());
                    loaded = crate::credential_store::off_async_worker(|| {
                        Self::load_refresh_chain(
                            self.credential_user,
                            self.rotation_owner,
                            &account,
                        )
                    });
                }
                let Loaded {
                chain: (rt, te, un),
                stored_token,
                stored_key,
                generation,
                clock,
                source,
            } = match loaded {
                LoadedChain::Chain(loaded) => loaded,
                LoadedChain::Nothing(held) => {
                    if account == own {
                        // What the key holds, not what was handed out: a
                        // chain that cannot be used is still there, and is not
                        // a change when it is found again.
                        own_seen = held;
                        #[cfg(test)]
                        chain_tests::after_candidate_miss(&self.profile_id);
                    }
                    continue;
                }
                LoadedChain::Busy => {
                    return Err(ProviderError::ConnectionFailed(
                        "jottacloud: the stored refresh chain kept changing while it was read; try again"
                            .to_string(),
                    ))
                }
                // Not passed over for the next key or the login token: the
                // withheld chain is this key's live one.
                LoadedChain::Withheld(reason) => {
                    return Err(ProviderError::ConnectionFailed(format!(
                        "jottacloud: the stored refresh chain cannot be used now ({reason}); try again"
                    )))
                }
            };
                {
                    // The counts the chain was read with are the ones its
                    // rotation is checked against: a deletion that completed
                    // before it was read removed some other chain. A kept
                    // rotation brings the count of the key its chain was loaded
                    // from, as its connection read it.
                    let mut generations = self
                        .chain_generations
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    generations.insert(account.clone(), generation);
                    if let Some((source, generation)) = &source {
                        generations.insert(source.clone(), *generation);
                    }
                }
                // And so is the clock: a delete of the key in this process before
                // the read removed some other chain.
                self.loaded_since = Some((account.clone(), clock));
                if account == own {
                    own_seen = Some(stored_key);
                }
                // The key besides its own whose deletion drops this chain's
                // rotation: the one it was loaded from, or, for a kept rotation
                // loaded again from the profile's key, the one its chain was.
                let depends_on = if account != own {
                    Some(account.clone())
                } else {
                    source.map(|(source, _)| source)
                };
                if !self.knows_deletions_of(&[&account, &own]) {
                    return Err(ProviderError::ConnectionFailed(
                    "jottacloud: the deletions of the stored refresh chain could not be read; try again"
                        .to_string(),
                ));
                }
                // The endpoint is logged without userinfo or query: a saved
                // chain's token_endpoint can carry a secret there.
                let te_for_log = endpoint_for_log(&te);
                jotta_log(&format!(
                "Found persisted refresh token ({} chars) for {} under {}, attempting reconnection at {}",
                rt.len(),
                mask_credential(&un),
                account,
                te_for_log
            ));

                let own_changed = {
                    // What this connection knows the keys hold, read before the
                    // exchange: the one it loaded, and the profile's own key when
                    // the chain came from another (empty when it has none), so a
                    // chain imported into either meanwhile is not written over.
                    // The profile's key is the baseline only while it still holds
                    // what its own load saw: one that holds a chain written since
                    // is the profile's chain, not a destination for this one.
                    let mut known = self.stored_tokens.lock().unwrap_or_else(|e| e.into_inner());
                    known.clear();
                    known.insert(
                        account.clone(),
                        zeroize::Zeroizing::new(stored_token.clone()),
                    );
                    let mut changed = false;
                    if account != own {
                        let own_now = crate::credential_store::off_async_worker(|| {
                            crate::credential_store::CredentialStore::from_cache().and_then(
                                |store| Self::stored_chain_now(&store, self.credential_user, &own),
                            )
                        });
                        if let Some((own_now_token, own_now_json, _)) = own_now {
                            // The same sign-in fields the load saw: a repair
                            // of the endpoint under an unchanged token is a
                            // change too, and the selection is tried again.
                            let own_now_key =
                                chain_signin_key(own_now_json.as_deref().map(|j| j.as_str()));
                            if !own_now_key.is_empty()
                                && own_seen.as_deref() != Some(own_now_key.as_str())
                            {
                                changed = true;
                            } else {
                                known.insert(own.clone(), zeroize::Zeroizing::new(own_now_token));
                            }
                        }
                    }
                    changed
                };
                if own_changed {
                    if restarted {
                        return Err(ProviderError::ConnectionFailed(
                        "jottacloud: the profile's refresh chain changed while it was read; try again"
                            .to_string(),
                    ));
                    }
                    restarted = true;
                    continue 'select;
                }
                // A kept rotation's source that still holds the chain handed out
                // holds the token this exchange consumes: it is written with the
                // profile's key, so its reader (an unbound CLI) is not left with
                // it. So is a source whose own kept rotation is that same chain,
                // filed on what the source still holds: that source's reader would
                // be handed the consumed chain next. Holding another chain, it is
                // only checked.
                let source_written = account != own
                    || depends_on.as_deref().is_some_and(|source| {
                        let source_now = crate::credential_store::off_async_worker(|| {
                            crate::credential_store::CredentialStore::from_cache().and_then(
                                |store| {
                                    Self::stored_token_now(&store, self.credential_user, source)
                                },
                            )
                        });
                        let kept_there = self.rotation_owner.is_some_and(|owner| {
                            PENDING_ROTATIONS
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&(owner, source.to_string()))
                                .and_then(|json| {
                                    serde_json::from_str::<serde_json::Value>(json).ok()
                                })
                                .is_some_and(|filed| {
                                    let Some(now) = source_now.as_deref() else {
                                        return false;
                                    };
                                    if filed["refresh_token"].as_str() != Some(rt.as_str()) {
                                        return false;
                                    }
                                    // The singleton still holding the token
                                    // the rotation consumed is the same
                                    // continuation `hand_out` accepts: its
                                    // chain was spent, not written outside.
                                    filed[PENDING_BASE].as_str() == Some(now)
                                        || consumed_tokens_of(&filed)
                                            .iter()
                                            .any(|token| token.as_str() == now)
                                })
                        });
                        let holds = source_now.as_deref() == Some(rt.as_str()) || kept_there;
                        if let Some(source_now) = source_now.filter(|_| holds) {
                            self.stored_tokens
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(source.to_string(), zeroize::Zeroizing::new(source_now));
                        }
                        holds
                    });
                *self.consumed.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(zeroize::Zeroizing::new(rt.clone()));
                // J1 root cause: Jotta's OIDC rejects uppercase `REFRESH_TOKEN`
                // as `unsupported_grant_type`. Use the RFC 6749 lowercase form.
                let form_body = format!(
                    "grant_type=refresh_token&refresh_token={}&client_id=jottacli",
                    urlencoding::encode(&rt),
                );
                let resp = self
                    .client
                    .post(&te)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(form_body)
                    .send()
                    .await
                    .map_http_err(|e| {
                        ProviderError::AuthenticationFailed(format!(
                            "Refresh token exchange failed: {}",
                            e
                        ))
                    })?;

                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    // Only a definitive refusal (`invalid_grant`) kills the
                    // chain and moves to the next candidate: a 503 or any
                    // other failure is transient, the chain stays usable and
                    // the login token (single use) is not spent on it.
                    let refused = serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_string))
                        .is_some_and(|error| error == "invalid_grant");
                    if !refused {
                        return Err(ProviderError::ConnectionFailed(format!(
                            "jottacloud: the token endpoint answered {status} for the stored chain; try again"
                        )));
                    }
                    jotta_log(&format!(
                    "Persisted refresh token under {} rejected by Jotta OIDC (status={}, body={}): trying the next chain",
                    account,
                    status,
                    sanitize_api_error(&body)
                ));
                    // A refused chain is dead for everyone: clear it so no client
                    // reads it again and falls through to the login token. Both
                    // copies must go: the raw vault key AND the active user's
                    // partition mirror, which `resolve_active_credential` reads
                    // FIRST. Deleting only the vault key left the mirror in place,
                    // so every later read (this provider, the profile export)
                    // found the same dead chain again. Measured 2026-09-02: three
                    // exports in a row carried a 707-char chain Jotta refused
                    // with the same `invalid_grant` on the other station.
                    // Another user's chain lived only in its partition; the vault
                    // key of the same name belongs to the legacy owner.
                    // A pending rotation Jotta refused is dead too: dropped,
                    // unless a newer rotation has replaced it meanwhile.
                    // Each copy goes only while it still holds the chain this
                    // connection saw in the key (`stored_token`), compared on its
                    // own: a chain imported while the exchange was with Jotta
                    // stays, and so does a vault copy holding another chain than
                    // the row this connection read.
                    crate::credential_store::off_async_worker(|| {
                        if let Some(owner) = self.rotation_owner {
                            let key = (owner, account.clone());
                            let mut pending =
                                PENDING_ROTATIONS.lock().unwrap_or_else(|e| e.into_inner());
                            let refused = pending.get(&key).is_some_and(|json| {
                                serde_json::from_str::<serde_json::Value>(json)
                                    .ok()
                                    .and_then(|v| v["refresh_token"].as_str().map(|t| t == rt))
                                    .unwrap_or(false)
                            });
                            if refused {
                                pending.remove(&key);
                            }
                        }
                        // The token this exchange submitted is what a copy
                        // must still hold to go: a stored chain that differs
                        // from it (another import's, a pending's) stays.
                        let observed = rt.as_str();
                        let holds_observed = |copy: &str| {
                            !observed.is_empty() && stored_refresh_token(Some(copy)) == observed
                        };
                        let Some(store) = crate::credential_store::CredentialStore::from_cache()
                        else {
                            jotta_log(&format!(
                                "The refused chain {account} stays: the vault is not open"
                            ));
                            return;
                        };
                        let private = crate::user_partitions::private_token_user(
                            self.credential_user,
                            "jottacloud_refresh",
                        )
                        .map_or(true, |user| user.is_some());
                        if !private {
                            let vault = match store.get_secret(&account) {
                                Ok(copy) if holds_observed(&copy) => store
                                    .delete_secret_if_unchanged(&account, &copy)
                                    .map(|_| ())
                                    .map_err(|e| e.to_string()),
                                Ok(_)
                                | Err(crate::credential_store::CredentialError::NotFound(_)) => {
                                    Ok(())
                                }
                                Err(e) => Err(e.to_string()),
                            };
                            if let Err(e) = vault {
                                jotta_log(&format!(
                                    "The refused chain {account} stays in the vault: {e}"
                                ));
                            }
                        }
                        // The row of the account this connection reads (the active
                        // one when unbound); the vault-only scope has none.
                        let user = match self.credential_user {
                            Some(crate::user_partitions::LEGACY_ONLY_ACCOUNT) => Ok(None),
                            Some(user) => Ok(Some(user)),
                            None => crate::user_partitions::active_user_id_for_write(),
                        };
                        let unmirrored = user.and_then(|user| match user {
                            Some(user) => crate::user_partitions::delete_user_credential_where(
                                &store,
                                user,
                                &account,
                                &holds_observed,
                            )
                            .map(|_| ()),
                            None => Ok(()),
                        });
                        if let Err(e) = unmirrored {
                            jotta_log(&format!(
                                "The refused chain {account} stays in the account's partition: {e}"
                            ));
                        }
                    });
                    continue;
                }

                let token_resp: TokenResponse = resp.json().await.map_http_err(|e| {
                    ProviderError::AuthenticationFailed(format!(
                        "Refresh response parse failed: {}",
                        e
                    ))
                })?;
                if token_resp.access_token.is_none() {
                    continue;
                }

                self.username = un;
                self.access_token = SecretString::from(token_resp.access_token.unwrap_or_default());
                // Jotta rotates the refresh token at every exchange. Persisting
                // the rotated value is mandatory: if we keep the old one in the
                // on-disk slot, the next invocation reads an already-consumed
                // token and falls through to the (one-shot) login token, which
                // returns "Login token expired or already used". The prior
                // behaviour only updated the in-memory field (J1 finding).
                self.refresh_token = SecretString::from(token_resp.refresh_token.unwrap_or(rt));
                self.token_endpoint = te;
                let expires_in = token_resp.expires_in.unwrap_or(3600);
                self.token_expiry = Instant::now() + std::time::Duration::from_secs(expires_in);
                self.refresh_source_account = depends_on;
                self.refresh_source_written = source_written;
                self.login_chain = false;

                self.persist_refresh_token();
                // The save runs off the async worker and can still be
                // refused (a deleted chain, a pending rotation): claim the
                // exchange, not the write.
                jotta_log("Reconnected using persisted refresh token; rotated token save queued");
                return Ok(true);
            }
            break;
        }
        jotta_log("No usable persisted refresh token in vault: will use login token");
        Ok(false)
    }

    // ─── HTTP Helpers ───────────────────────────────────────────────────

    async fn get_with_retry(&mut self, url: &str) -> Result<reqwest::Response, ProviderError> {
        self.refresh_if_needed().await?;
        let request = self
            .client
            .get(url)
            .header(AUTHORIZATION, self.auth_header())
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("Request failed: {}", e)))
    }

    /// POST with no body and no `Content-Type`.
    ///
    /// JFS routes a POST on a *file* URL by content type: an
    /// `application/octet-stream` POST is an upload, so the delete/trash
    /// parameters in the query string were never reached and the call came
    /// back `404 Not Found` with an XML error body (#397). Command-style POSTs
    /// (`?dl`, `?rm`, `?dlDir`, `?rmDir`, `?mv`, `?restore`) must therefore go
    /// out bare, exactly as the reference JFS clients send them.
    async fn post_command_with_retry(
        &mut self,
        url: &str,
    ) -> Result<reqwest::Response, ProviderError> {
        self.refresh_if_needed().await?;
        let request = self
            .client
            .post(url)
            .header(AUTHORIZATION, self.auth_header())
            .header(CONTENT_LENGTH, "0")
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(format!("Build request failed: {}", e)))?;
        send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| ProviderError::ConnectionFailed(format!("Request failed: {}", e)))
    }

    /// JFS `mv` (a file) or `mvDir` (a folder) from `resolved_from` to
    /// `resolved_to`.
    async fn move_on_server(
        &mut self,
        resolved_from: &str,
        resolved_to: &str,
    ) -> Result<(), ProviderError> {
        // Use move operation for rename. Encode the destination path segments
        // (not the account identifiers) before building the move target.
        let encoded_to_path: String = resolved_to
            .trim_start_matches('/')
            .split('/')
            .map(|s| crate::restricted_chars::encode_leaf(ProviderType::Jottacloud, s))
            .collect::<Vec<_>>()
            .join("/");
        let to_jfs = format!(
            "/{}/{}/{}/{}",
            self.username, self.config.device, self.config.mountpoint, encoded_to_path
        );
        // JFS: files take `mv`, directories take `mvDir` (and a trailing slash
        // on the source). `?mv=` on a folder 404s (#397).
        let is_dir = self
            .stat(resolved_from)
            .await
            .map(|e| e.is_dir)
            .unwrap_or(false);
        let mut from_url = self.jfs_url(resolved_from);
        if is_dir && !from_url.ends_with('/') {
            from_url.push('/');
        }
        let url = format!(
            "{}?{}={}",
            from_url,
            if is_dir { "mvDir" } else { "mv" },
            urlencoding::encode(&to_jfs)
        );

        let resp = self.post_command_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            // A live 404 is "not found here", not "exists only in Trash".
            // Retrying as a Trash-to-Trash rename can move a homonym in
            // Trash and return Ok while the live object was never touched
            // (F-652-2), so the status is reported as it came.
            //
            // A Trash-to-Trash rename exists as `rename_in_trash`, but
            // NOTHING calls it yet: there is no Tauri command and no button
            // in JottacloudTrashManager, so it must not be described as
            // reachable.
            //
            // Keeping it is a DECLARED exception to the house rule "remove
            // dead code immediately" (CLAUDE.md). The reason: issue #397
            // reports this exact operation failing for a user, and this is
            // its implementation with its tests. Deleting it would throw away
            // the only answer to that report and make whoever takes #397
            // write it again. The exception lasts as long as the reason: if
            // #397 does not wire it during this release cycle, it goes.
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Rename {} → {} failed ({}): {}",
                resolved_from,
                resolved_to,
                status,
                sanitize_api_error(&body)
            )));
        }

        jotta_log(&format!("Renamed {} → {}", resolved_from, resolved_to));
        Ok(())
    }

    /// What JFS holds at `resolved`: a listed item, nothing, or an upload
    /// that has not completed.
    ///
    /// Only a 404 says the path is absent. Any other refusal (an expired
    /// token, a 5xx) says nothing about it, and read as absent it made the
    /// look before a rename report a taken name as free. A 200 without a
    /// completed live file is a tombstone (a file in the trash, still
    /// answered at its old path: absent), an upload in progress, or a body
    /// this look cannot read (an error).
    async fn look_at(&mut self, resolved: &str) -> Result<JfsLook, ProviderError> {
        let url = self.jfs_url(resolved);
        let resp = self.get_with_retry(&url).await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(JfsLook::Absent);
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let detail = format!(
                "Stat {resolved} failed ({status}): {}",
                sanitize_api_error(&body)
            );
            return Err(match status.as_u16() {
                401 => ProviderError::AuthenticationFailed(detail),
                403 => ProviderError::PermissionDenied(detail),
                _ => ProviderError::ServerError(detail),
            });
        }

        let xml = resp.text().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to read response: {}", e))
        })?;

        // Check if response is a folder or file
        let (_, name) = Self::split_path(resolved);
        let is_dir = xml.contains("<folders>") || xml.contains("<folder ");
        if is_dir {
            return Ok(JfsLook::Entry(Box::new(RemoteEntry {
                name,
                path: resolved.to_string(),
                is_dir: true,
                size: 0,
                modified: None,
                permissions: None,
                owner: None,
                group: None,
                is_symlink: false,
                link_target: None,
                metadata: HashMap::new(),
                mime_type: None,
            })));
        }
        // Try to parse as file listing (parent folder containing the file)
        if let Some(entry) = Self::parse_folder_xml(&xml, resolved).into_iter().next() {
            return Ok(JfsLook::Entry(Box::new(entry)));
        }
        if Self::jfs_root_file_is_tombstone(&xml) {
            return Ok(JfsLook::Absent);
        }
        if Self::jfs_root_element(&xml).as_deref() == Some("file") {
            return Ok(JfsLook::IncompleteUpload);
        }
        Err(ProviderError::ParseError(format!(
            "Cannot tell what is at {resolved}: JFS answered 200 without a file or a folder"
        )))
    }

    /// The look before a rename or a replace onto `to`, also taken by an
    /// upload that has not completed, which no listing shows.
    async fn look_before_moving_onto(
        &mut self,
        from: &str,
        to: &str,
    ) -> Result<Option<RemoteEntry>, ProviderError> {
        match self.look_at(to).await? {
            JfsLook::Entry(found)
                if super::is_the_source_under_another_case(from, to, &found.name) =>
            {
                Ok(None)
            }
            JfsLook::Entry(found) => Ok(Some(*found)),
            JfsLook::Absent => Ok(None),
            JfsLook::IncompleteUpload => Err(ProviderError::AlreadyExists(format!(
                "{to}: an upload that has not completed holds the name; delete it, or \
                 upload the file again to complete it"
            ))),
        }
    }

    // ─── Path Helpers ───────────────────────────────────────────────────
    // ─── Path Helpers ───────────────────────────────────────────────────

    /// Build full JFS URL: /jfs/{username}/{device}/{mountpoint}/{path}
    fn jfs_url(&self, path: &str) -> String {
        let clean = path.trim_start_matches('/');
        let user = urlencoding::encode(&self.username);
        let device = urlencoding::encode(&self.config.device);
        let mount = urlencoding::encode(&self.config.mountpoint);
        if clean.is_empty() {
            format!("{}/{}/{}/{}", self.jfs_base(), user, device, mount)
        } else {
            // Reversible restricted-character encoding goes BEFORE URL
            // percent-encoding on the way out (decoding happens after the name
            // is read back from the response XML). Names a user could not
            // otherwise store on Jottacloud round-trip via the encoded form.
            let encoded_path: String = clean
                .split('/')
                .map(|s| {
                    let enc = crate::restricted_chars::encode_leaf(ProviderType::Jottacloud, s);
                    urlencoding::encode(&enc).into_owned()
                })
                .collect::<Vec<_>>()
                .join("/");
            format!(
                "{}/{}/{}/{}/{}",
                self.jfs_base(),
                user,
                device,
                mount,
                encoded_path
            )
        }
    }

    fn normalize_path(path: &str) -> String {
        // Spaces are part of a name: ` a` and `a ` are not `a`.
        let path = path.replace('\\', "/");
        if path.is_empty() || path == "/" {
            return "/".to_string();
        }
        let p = if path.starts_with('/') {
            path
        } else {
            format!("/{}", path)
        };
        p.trim_end_matches('/').to_string()
    }

    fn resolve_path(&self, path: &str) -> String {
        if path.is_empty() || path == "." {
            return self.current_path.clone();
        }
        // `normalize_path` takes `\` for a separator: a leading one is the root too.
        if path.starts_with(['/', '\\']) {
            return Self::normalize_path(path);
        }
        let base = self.current_path.trim_end_matches('/');
        Self::normalize_path(&format!("{}/{}", base, path))
    }

    fn split_path(path: &str) -> (String, String) {
        let normalized = Self::normalize_path(path);
        if let Some(pos) = normalized.rfind('/') {
            let parent = if pos == 0 {
                "/".to_string()
            } else {
                normalized[..pos].to_string()
            };
            let name = normalized[pos + 1..].to_string();
            (parent, name)
        } else {
            ("/".to_string(), normalized)
        }
    }

    // ─── Discovery Helpers ────────────────────────────────────────────

    /// Parse device names from /jfs/{username} XML response.
    /// Looks for <device><name>text</name></device> under <devices>.
    fn parse_device_names(xml: &str) -> Vec<String> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut names = Vec::new();
        let mut reader = Reader::from_str(xml);
        // No trim_text: name fragments around XML entities must survive
        // intact; the name accumulates and is trimmed once at element end.
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();
        let mut in_devices = false;
        let mut in_device = false;
        let mut in_name = false;
        let mut current_name = String::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => {
                    let tag = e.name().as_ref().to_string();
                    match tag.as_str() {
                        "devices" => in_devices = true,
                        "device" if in_devices => in_device = true,
                        "name" if in_device => {
                            in_name = true;
                            current_name.clear();
                        }
                        _ => {}
                    }
                }
                Ok(Event::End(ref e)) => {
                    let tag = e.name().as_ref().to_string();
                    match tag.as_str() {
                        "devices" => {
                            in_devices = false;
                            in_device = false;
                        }
                        "device" => in_device = false,
                        "name" => {
                            in_name = false;
                            let trimmed = current_name.trim().to_string();
                            if !trimmed.is_empty() {
                                names.push(trimmed);
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Event::Text(ref e)) if in_name => {
                    current_name.push_str(e.as_ref());
                }
                Ok(Event::GeneralRef(ref e)) if in_name => {
                    if let Some(ch) = super::xml_text::xml_entity_to_str(e.as_ref()) {
                        current_name.push_str(&ch);
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        names
    }

    /// Parse mountpoint names from /jfs/{username}/{device} XML response.
    /// Looks for <mountPoint name="..."> elements.
    fn parse_mountpoint_names(xml: &str) -> Vec<String> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut names = Vec::new();
        let mut reader = Reader::from_str(xml);
        // No trim_text: name fragments around XML entities must survive
        // intact; the name accumulates and is trimmed once at element end.
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();
        // JFS nests the name as a child element:
        //   <mountPoints><mountPoint><name>Archive</name>...
        // Reading only a `name` attribute made discovery return an empty list
        // against the live API, silently falling back to the configured
        // mountpoint (#397). Both shapes are accepted now.
        let mut in_mount_point = false;
        let mut in_name = false;
        let mut current_name = String::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                    let tag = e.name().as_ref().to_string();
                    if tag == "mountPoint" {
                        in_mount_point = true;
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == "name" {
                                // Account-level mountpoint name: an identifier,
                                // not a user filename, so it is NOT decoded.
                                let name = super::xml_text::attr_value(&attr);
                                if !name.is_empty() {
                                    names.push(name);
                                }
                            }
                        }
                    } else if tag == "name" && in_mount_point {
                        in_name = true;
                        current_name.clear();
                    }
                }
                Ok(Event::Text(ref e)) if in_name => {
                    current_name.push_str(e.as_ref());
                }
                Ok(Event::GeneralRef(ref e)) if in_name => {
                    if let Some(ch) = super::xml_text::xml_entity_to_str(e.as_ref()) {
                        current_name.push_str(&ch);
                    }
                }
                Ok(Event::End(ref e)) => {
                    let tag = e.name().as_ref().to_string();
                    if tag == "mountPoint" {
                        in_mount_point = false;
                    } else if tag == "name" {
                        in_name = false;
                        let trimmed = current_name.trim().to_string();
                        if !trimmed.is_empty() && !names.contains(&trimmed) {
                            names.push(trimmed);
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        names
    }

    /// Auto-discover device and mountpoint from the user's account.
    /// Queries /jfs/{username} for devices, then /jfs/{username}/{device} for mountpoints.
    /// Falls back to configured defaults if discovery fails.
    async fn discover_device_mountpoint(&mut self) -> Result<(), ProviderError> {
        // Step 1: Query user root to find devices
        let user_url = format!("{}/{}", JFS_BASE, self.username);
        let resp = self.get_with_retry(&user_url).await;

        if let Ok(resp) = resp {
            if resp.status().is_success() {
                let xml = resp.text().await.unwrap_or_default();
                jotta_log(&format!(
                    "Device discovery XML ({} bytes): {}",
                    xml.len(),
                    &xml[..xml.floor_char_boundary(500)]
                ));
                let devices = Self::parse_device_names(&xml);
                jotta_log(&format!("Available devices: {:?}", devices));

                // Pick device: prefer configured, then "Jotta", then first available
                if !devices.is_empty() && !devices.contains(&self.config.device) {
                    if devices.contains(&"Jotta".to_string()) {
                        self.config.device = "Jotta".to_string();
                    } else {
                        self.config.device = devices[0].clone();
                    }
                }
            }
        }

        // Step 2: Query device to find mountpoints
        let device_url = format!("{}/{}/{}", JFS_BASE, self.username, self.config.device);
        let resp = self.get_with_retry(&device_url).await;

        if let Ok(resp) = resp {
            if resp.status().is_success() {
                let xml = resp.text().await.unwrap_or_default();
                jotta_log(&format!(
                    "Mountpoint discovery XML ({} bytes): {}",
                    xml.len(),
                    &xml[..xml.floor_char_boundary(500)]
                ));
                let mountpoints = Self::parse_mountpoint_names(&xml);
                jotta_log(&format!(
                    "Available mountpoints on {}: {:?}",
                    self.config.device, mountpoints
                ));

                // Pick mountpoint: prefer configured, then "Archive", then "Sync", then first
                if !mountpoints.is_empty() && !mountpoints.contains(&self.config.mountpoint) {
                    if mountpoints.contains(&"Archive".to_string()) {
                        self.config.mountpoint = "Archive".to_string();
                    } else if mountpoints.contains(&"Sync".to_string()) {
                        self.config.mountpoint = "Sync".to_string();
                    } else {
                        self.config.mountpoint = mountpoints[0].clone();
                    }
                }
            }
        }

        jotta_log(&format!(
            "Using device={}, mountpoint={}",
            self.config.device, self.config.mountpoint
        ));
        Ok(())
    }

    // ─── XML Parsing ────────────────────────────────────────────────────

    /// Parse JFS XML folder listing into RemoteEntry items.
    /// Handles both `<folder>` and `<mountPoint>` as root elements.
    /// Handles both full `<folder name="X">...</folder>` and self-closing `<folder name="X"/>`.
    /// Only includes files with state=COMPLETED (skips INCOMPLETE, CORRUPT, ADDED).
    fn parse_folder_xml(xml: &str, base_path: &str) -> Vec<RemoteEntry> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut entries = Vec::new();
        let mut reader = Reader::from_str(xml);
        // Entry names arrive as attributes (xml_text::attr_value); element
        // text holds the scalars. A scalar can still carry an entity (a MIME
        // parameter such as `name=&quot;A &amp; B&quot;`), which quick-xml
        // hands over in pieces, so each element's pieces are joined in
        // `current_text` and the value is applied, trimmed once, at its end
        // tag. No trim_text: it trims every piece, spaces next to an entity
        // included.
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();

        let mut depth: u32 = 0;
        let mut root_depth: Option<u32> = None;

        // Folder section: <folders> wrapper inside root
        let mut in_folders_section = false;
        let mut folders_section_depth: u32 = 0;
        let mut child_folder_depth: Option<u32> = None; // skip nested content

        // File parsing state
        let mut in_file = false;
        let mut in_revision = false;
        let mut current_name = String::new();
        let mut current_size: u64 = 0;
        let mut current_modified = String::new();
        let mut current_mime = String::new();
        let mut current_md5 = String::new();
        let mut current_state = String::new();
        let mut current_deleted = false; // skip trashed files
        let mut current_tag = String::new();
        let mut current_text = String::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => {
                    let tag = e.name().as_ref().to_string();
                    depth += 1;

                    match tag.as_str() {
                        "folder" | "mountPoint" if root_depth.is_none() => {
                            root_depth = Some(depth);
                        }
                        "folders"
                            if root_depth == Some(depth - 1) && child_folder_depth.is_none() =>
                        {
                            in_folders_section = true;
                            folders_section_depth = depth;
                        }
                        "folder"
                            if child_folder_depth.is_none()
                                && (in_folders_section
                                    || (root_depth.is_some()
                                        && depth == root_depth.unwrap() + 1)) =>
                        {
                            // Direct child folder (full element): inside <folders> or direct child of root
                            let mut name = String::new();
                            let mut is_deleted = false;
                            for attr in e.attributes().flatten() {
                                if attr.key.as_ref() == "name" {
                                    name = crate::restricted_chars::decode_leaf(
                                        ProviderType::Jottacloud,
                                        &super::xml_text::attr_value(&attr),
                                    );
                                }
                                if attr.key.as_ref() == "deleted" {
                                    is_deleted = true;
                                }
                            }
                            if !name.is_empty() && !is_deleted {
                                let entry_path = if base_path == "/" {
                                    format!("/{}", name)
                                } else {
                                    format!("{}/{}", base_path, name)
                                };
                                entries.push(RemoteEntry {
                                    name,
                                    path: entry_path,
                                    is_dir: true,
                                    size: 0,
                                    modified: None,
                                    permissions: None,
                                    owner: None,
                                    group: None,
                                    is_symlink: false,
                                    link_target: None,
                                    metadata: HashMap::new(),
                                    mime_type: None,
                                });
                            }
                            child_folder_depth = Some(depth);
                        }
                        "file" if !in_file && child_folder_depth.is_none() => {
                            in_file = true;
                            current_name.clear();
                            current_size = 0;
                            current_modified.clear();
                            current_mime.clear();
                            current_md5.clear();
                            current_state.clear();
                            current_deleted = false;
                            for attr in e.attributes().flatten() {
                                if attr.key.as_ref() == "name" {
                                    current_name = crate::restricted_chars::decode_leaf(
                                        ProviderType::Jottacloud,
                                        &super::xml_text::attr_value(&attr),
                                    );
                                }
                                // A trashed file stays in its folder listing as a
                                // tombstone carrying `deleted="<timestamp>"`, the
                                // same marker the folder branch already honours.
                                // Only the `<deleted>` *element* form was checked
                                // here, so a file moved to the recycle bin kept
                                // showing as live and the delete looked like a
                                // no-op (#397).
                                if attr.key.as_ref() == "deleted" {
                                    current_deleted = true;
                                }
                            }
                        }
                        "currentRevision" if in_file => {
                            in_revision = true;
                        }
                        _ => {
                            current_tag = tag;
                            current_text.clear();
                        }
                    }
                }
                Ok(Event::Empty(ref e)) => {
                    let tag = e.name().as_ref().to_string();

                    if tag == "folder"
                        && child_folder_depth.is_none()
                        && (in_folders_section
                            || (root_depth.is_some() && depth == root_depth.unwrap()))
                    {
                        // Self-closing <folder name="X"/>: direct child
                        let mut name = String::new();
                        let mut is_deleted = false;
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == "name" {
                                name = crate::restricted_chars::decode_leaf(
                                    ProviderType::Jottacloud,
                                    &super::xml_text::attr_value(&attr),
                                );
                            }
                            if attr.key.as_ref() == "deleted" {
                                is_deleted = true;
                            }
                        }
                        if !name.is_empty() && !is_deleted {
                            let entry_path = if base_path == "/" {
                                format!("/{}", name)
                            } else {
                                format!("{}/{}", base_path, name)
                            };
                            entries.push(RemoteEntry {
                                name,
                                path: entry_path,
                                is_dir: true,
                                size: 0,
                                modified: None,
                                permissions: None,
                                owner: None,
                                group: None,
                                is_symlink: false,
                                link_target: None,
                                metadata: HashMap::new(),
                                mime_type: None,
                            });
                        }
                    }
                }
                Ok(Event::End(ref e)) => {
                    let tag = e.name().as_ref().to_string();

                    match tag.as_str() {
                        "folders" if in_folders_section && depth == folders_section_depth => {
                            in_folders_section = false;
                        }
                        "folder" if child_folder_depth == Some(depth) => {
                            child_folder_depth = None;
                        }
                        "file" if in_file => {
                            in_file = false;
                            in_revision = false;
                            if current_state == "COMPLETED"
                                && !current_deleted
                                && !current_name.is_empty()
                            {
                                let entry_path = if base_path == "/" {
                                    format!("/{}", current_name)
                                } else {
                                    format!("{}/{}", base_path, current_name)
                                };
                                let mut metadata = HashMap::new();
                                if !current_md5.is_empty() {
                                    metadata.insert("md5".to_string(), current_md5.clone());
                                }
                                entries.push(RemoteEntry {
                                    name: current_name.clone(),
                                    path: entry_path,
                                    is_dir: false,
                                    size: current_size,
                                    modified: if current_modified.is_empty() {
                                        None
                                    } else {
                                        Some(current_modified.clone())
                                    },
                                    permissions: None,
                                    owner: None,
                                    group: None,
                                    is_symlink: false,
                                    link_target: None,
                                    metadata,
                                    mime_type: if current_mime.is_empty() {
                                        None
                                    } else {
                                        Some(current_mime.clone())
                                    },
                                });
                            }
                        }
                        "currentRevision" => {
                            in_revision = false;
                        }
                        // The end of a scalar element: its pieces are all in.
                        _ if in_file && tag == current_tag => {
                            let text = current_text.trim();
                            // <deleted> tag at file level (outside revision) marks trashed files
                            if current_tag == "deleted" && !text.is_empty() {
                                current_deleted = true;
                            }
                            if in_revision {
                                match current_tag.as_str() {
                                    "size" => {
                                        current_size = text.parse().unwrap_or(0);
                                    }
                                    "mime" => {
                                        current_mime = text.to_string();
                                    }
                                    "md5" => {
                                        current_md5 = text.to_string();
                                    }
                                    "state" => {
                                        current_state = text.to_string();
                                    }
                                    "modified" | "updated" if current_modified.is_empty() => {
                                        current_modified = Self::parse_jotta_time(text);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }

                    depth = depth.saturating_sub(1);
                    current_tag.clear();
                    current_text.clear();
                }
                Ok(Event::Text(ref e)) => {
                    if in_file && !current_tag.is_empty() {
                        current_text.push_str(e.as_ref());
                    }
                }
                Ok(Event::GeneralRef(ref e)) => {
                    if in_file && !current_tag.is_empty() {
                        if let Some(expanded) = super::xml_text::xml_entity_to_str(e.as_ref()) {
                            current_text.push_str(&expanded);
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }

        entries
    }

    /// Parse Jottacloud time format "2006-01-02-T15:04:05Z0700" into ISO 8601
    fn parse_jotta_time(s: &str) -> String {
        // JFS puts a dash before the T. The listings the tests here quote are
        // all UTC ("2024-03-04-T08:09:10Z"); a numeric offset without a colon
        // ("2023-01-15-T10:30:45+0100") and RFC 3339 are parsed as well.
        let cleaned = s.replace("-T", "T");
        // Converted to UTC before formatting: the format ends in a literal
        // `Z`, and formatting the parsed offset time printed its local hour
        // under that `Z`, off by the offset.
        let parsed = chrono::DateTime::parse_from_str(&cleaned, "%Y-%m-%dT%H:%M:%S%z")
            .or_else(|_| chrono::DateTime::parse_from_rfc3339(&cleaned));
        match parsed {
            Ok(dt) => dt
                .with_timezone(&chrono::Utc)
                .format("%Y-%m-%d %H:%M:%SZ")
                .to_string(),
            Err(_) => cleaned,
        }
    }
}

// ─── StorageProvider Implementation ──────────────────────────────────────

#[async_trait]
impl StorageProvider for JottacloudProvider {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn provider_type(&self) -> ProviderType {
        ProviderType::Jottacloud
    }

    fn display_name(&self) -> String {
        format!("Jottacloud ({})", self.username)
    }

    async fn connect(&mut self) -> Result<(), ProviderError> {
        jotta_log("Connecting to Jottacloud");

        // Before the refresh attempt, whose failures fall back to the login
        // token: an account that cannot be read stops the connection before
        // either token is spent.
        crate::credential_store::off_async_worker(|| self.bind_credential_owner())?;
        // Strategy: try persisted refresh token first (avoids consuming the single-use login token).
        // If that fails, fall back to the login token from config.
        let used_refresh = refresh_or_login_token(self.try_connect_with_refresh().await)?;

        if !used_refresh {
            // A login starts a chain of its own: what an exchange that failed
            // read of the stored keys is not what this chain replaces.
            // Off the async worker: it may wait for another process to
            // create the vault, and it reads the partition database.
            crate::credential_store::off_async_worker(|| self.begin_login_chain())?;

            // Step 1: Decode login token
            let login_token = Self::decode_login_token(self.config.login_token.expose_secret())?;
            let username = login_token.username.unwrap_or_default();
            let auth_token = login_token.auth_token.unwrap_or_default();
            let well_known_link = login_token.well_known_link.unwrap_or_default();

            jotta_log(&format!(
                "Username: {}, discovering OIDC from well-known URL",
                username
            ));

            // Step 2: OIDC discovery
            let token_endpoint = self.discover_oidc(&well_known_link).await?;
            jotta_log(&format!("Token endpoint discovered: {}", token_endpoint));

            // Step 3: Exchange credentials for access token
            // Login tokens are single-use: if already consumed, this returns invalid_grant.
            let token_resp = self
                .exchange_token(&token_endpoint, &username, &auth_token)
                .await?;

            self.username = username;
            self.access_token = SecretString::from(token_resp.access_token.unwrap_or_default());
            self.refresh_token = SecretString::from(token_resp.refresh_token.unwrap_or_default());
            self.token_endpoint = token_endpoint;
            let expires_in = token_resp.expires_in.unwrap_or(3600);
            self.token_expiry = Instant::now() + std::time::Duration::from_secs(expires_in);
        }

        // Step 4: Verify by fetching customer info
        let url = format!("{}/account/v1/customer", API_BASE);
        let resp = self.get_with_retry(&url).await?;

        if resp.status().as_u16() == 401 {
            return Err(ProviderError::AuthenticationFailed(
                "Invalid credentials. Regenerate your Personal Login Token at jottacloud.com → Settings → Security".to_string()
            ));
        }
        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ConnectionFailed(format!(
                "jottacloud: {}",
                sanitize_api_error(&body)
            )));
        }

        let customer: CustomerInfo = resp.json().await.map_http_err(|e| {
            ProviderError::ConnectionFailed(format!("Failed to parse customer info: {}", e))
        })?;

        // Use customer info username for JFS paths (may differ from login token username)
        if let Some(ref u) = customer.username {
            if !u.is_empty() && *u != self.username {
                jotta_log(&format!(
                    "JFS username from customer info: {} (token had: {})",
                    mask_credential(u),
                    mask_credential(&self.username)
                ));
                self.username = u.clone();
            } else {
                jotta_log(&format!("Authenticated as: {}", mask_credential(u)));
            }
        }

        // Step 5: Auto-discover device and mountpoint
        self.discover_device_mountpoint().await?;

        // Step 6: Navigate to initial path
        self.current_path = "/".to_string();
        if let Some(ref initial) = self.config.initial_path {
            // As given: a name may begin or end with a space.
            let initial = initial.to_string();
            if !initial.is_empty() && initial != "/" {
                self.current_path = Self::normalize_path(&initial);
            }
        }

        self.connected = true;

        // Persist refresh token for future reconnections (login token is single-use)
        self.persist_refresh_token();

        jotta_log(&format!(
            "Connected (device={}, mountpoint={})",
            self.config.device, self.config.mountpoint
        ));
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<(), ProviderError> {
        self.connected = false;
        self.current_path = "/".to_string();
        self.access_token = SecretString::from(String::new());
        self.refresh_token = SecretString::from(String::new());
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn pwd(&mut self) -> Result<String, ProviderError> {
        Ok(self.current_path.clone())
    }

    async fn cd(&mut self, path: &str) -> Result<(), ProviderError> {
        let new_path = if path.starts_with('/') {
            Self::normalize_path(path)
        } else if path == ".." {
            let mut parts: Vec<&str> = self
                .current_path
                .split('/')
                .filter(|s| !s.is_empty())
                .collect();
            parts.pop();
            if parts.is_empty() {
                "/".to_string()
            } else {
                format!("/{}", parts.join("/"))
            }
        } else {
            let base = self.current_path.trim_end_matches('/');
            format!("{}/{}", base, path)
        };

        // Verify directory exists by listing it
        let url = self.jfs_url(&new_path);
        let resp = self.get_with_retry(&url).await?;
        if !resp.status().is_success() {
            return Err(ProviderError::NotFound(new_path.to_string()));
        }

        self.current_path = new_path;
        Ok(())
    }

    async fn cd_up(&mut self) -> Result<(), ProviderError> {
        self.cd("..").await
    }

    async fn list(&mut self, path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        let resolved = self.resolve_path(path);
        let url = self.jfs_url(&resolved);

        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            if status.as_u16() == 404 {
                return Err(ProviderError::NotFound(resolved.clone()));
            }
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "List {} failed ({}): {}",
                resolved,
                status,
                sanitize_api_error(&body)
            )));
        }

        let xml = resp.text().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Failed to read response: {}", e))
        })?;

        jotta_log(&format!(
            "List XML for '{}' ({} bytes): {}",
            resolved,
            xml.len(),
            &xml[..xml.floor_char_boundary(2000)]
        ));

        let entries = Self::parse_folder_xml(&xml, &resolved);
        jotta_log(&format!(
            "Parsed {} entries (dirs={}, files={})",
            entries.len(),
            entries.iter().filter(|e| e.is_dir).count(),
            entries.iter().filter(|e| !e.is_dir).count(),
        ));
        Ok(entries)
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path);
        let url = format!("{}?mode=bin", self.jfs_url(&resolved));

        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format!(
                "Download {} failed ({}): {}",
                resolved,
                status,
                sanitize_api_error(&body)
            )));
        }

        let total_size = resp.content_length().unwrap_or(0);
        let mut atomic = super::atomic_write::AtomicFile::new(local_path)
            .await
            .map_err(|e| {
                ProviderError::TransferFailed(format!("Create local file failed: {}", e))
            })?;

        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt;
        let mut downloaded: u64 = 0;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_http_err(|e| {
                ProviderError::TransferFailed(format!("Download stream error: {}", e))
            })?;
            atomic
                .write_all(&chunk)
                .await
                .map_err(|e| ProviderError::TransferFailed(format!("Write failed: {}", e)))?;
            downloaded += chunk.len() as u64;
            if let Some(ref cb) = progress {
                cb(downloaded, total_size);
            }
        }

        atomic.commit().await.map_err(|e| {
            ProviderError::TransferFailed(format!("Failed to finalize download: {}", e))
        })?;

        jotta_log(&format!("Downloaded {} ({} bytes)", resolved, downloaded));
        Ok(())
    }

    fn supports_resume(&self) -> bool {
        true
    }

    async fn resume_download(
        &mut self,
        remote_path: &str,
        local_path: &str,
        _offset: u64,
        on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path);
        let url = format!("{}?mode=bin", self.jfs_url(&resolved));

        // Ensure token is fresh before building the request closure
        self.refresh_if_needed().await?;
        let auth = self.auth_header();

        super::http_resumable_download(
            local_path,
            &super::atomic_write::ResumeSource::new(
                "jottacloud",
                &self.jfs_url(""),
                &self.username,
                &resolved,
            ),
            |range_header| {
                let mut req = self.client.get(&url).header(AUTHORIZATION, auth.clone());
                if let Some(range) = range_header {
                    req = req.header("Range", range);
                }
                req
            },
            on_progress,
        )
        .await
    }

    async fn upload(
        &mut self,
        local_path: &str,
        remote_path: &str,
        progress: Option<Box<dyn Fn(u64, u64) + Send>>,
    ) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(remote_path);
        // M9: Full file read into memory: Jottacloud's upload API requires the complete body
        // with an MD5 hash for deduplication. This limits practical upload size to available RAM.
        let data = tokio::fs::read(local_path)
            .await
            .map_err(|e| ProviderError::TransferFailed(format!("Read local file failed: {}", e)))?;

        let total_size = data.len() as u64;

        // Calculate MD5 for deduplication
        use md5::{Digest, Md5};
        let mut hasher = Md5::new();
        hasher.update(&data);
        let md5_hash = format!("{:x}", hasher.finalize());

        // Get file modification time in Jottacloud format: "2006-01-02-T15:04:05Z" (extra dash before T)
        let modified_time = tokio::fs::metadata(local_path)
            .await
            .ok()
            .and_then(|m| m.modified().ok())
            .map(|t| {
                let dt: chrono::DateTime<chrono::Utc> = t.into();
                dt.format("%Y-%m-%d-T%H:%M:%SZ").to_string()
            })
            .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%d-T%H:%M:%SZ").to_string());

        // Direct upload to up.jottacloud.com (rclone-compatible method)
        // POST https://up.jottacloud.com/jfs/{user}/{device}/{mountpoint}/{path}
        let clean = resolved.trim_start_matches('/');
        // Restricted-character encoding BEFORE URL percent-encoding (see jfs_url).
        let encoded_path: String = clean
            .split('/')
            .map(|s| {
                let enc = crate::restricted_chars::encode_leaf(ProviderType::Jottacloud, s);
                urlencoding::encode(&enc).into_owned()
            })
            .collect::<Vec<_>>()
            .join("/");
        let upload_url = format!(
            "{}/{}/{}/{}/{}",
            self.upload_base(),
            urlencoding::encode(&self.username),
            urlencoding::encode(&self.config.device),
            urlencoding::encode(&self.config.mountpoint),
            encoded_path
        );

        jotta_log(&format!("Upload URL: {}", upload_url));

        // Extract filename for multipart
        let filename = resolved.rsplit('/').next().unwrap_or("file").to_string();

        self.refresh_if_needed().await?;

        // Upload as multipart/form-data with "file" field (rclone-compatible).
        // The file part reports its bytes as they go out; 100 percent waits
        // for Jottacloud's answer (see `UploadProgress`). The payload is
        // already in memory, so a refused connection or an HTTP 429 rebuilds
        // the form from the same bytes. Any other HTTP response is not replayed.
        let progress = super::upload_progress::UploadProgress::new(progress, total_size);
        progress.start();
        let payload = bytes::Bytes::from(data);
        let auth = self.auth_header();
        let client = self.client.clone();
        let resp = super::send_rebuilt_on_connect_failure(
            || {
                let file_part = reqwest::multipart::Part::stream_with_length(
                    progress.bytes_body(payload.clone()),
                    total_size,
                )
                .file_name(filename.clone())
                .mime_str("application/octet-stream")
                .map_err(|e| ProviderError::TransferFailed(format!("Multipart error: {e}")))?;
                let form = reqwest::multipart::Form::new().part("file", file_part);
                Ok(client
                    .post(&upload_url)
                    .header(AUTHORIZATION, auth.clone())
                    .header("JMd5", &md5_hash)
                    .header("JSize", total_size.to_string())
                    .header("JCreated", &modified_time)
                    .header("JModified", &modified_time)
                    .multipart(form))
            },
            &HttpRetryConfig::default(),
            |error| {
                super::http_send_error(error, |error| {
                    ProviderError::TransferFailed(format!("Upload failed: {error}"))
                })
            },
        )
        .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            jotta_log(&format!(
                "Upload error response: {}",
                &body[..body.floor_char_boundary(1000)]
            ));
            return Err(ProviderError::TransferFailed(format!(
                "Upload failed ({}): {}",
                status,
                sanitize_api_error(&body)
            )));
        }

        progress.complete();

        jotta_log(&format!("Uploaded {} ({} bytes)", resolved, total_size));
        Ok(())
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), ProviderError> {
        let resolved = self.resolve_path(path);
        let url = format!("{}?mkDir=true", self.jfs_url(&resolved));

        let resp = self.post_command_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Mkdir {} failed ({}): {}",
                resolved,
                status,
                sanitize_api_error(&body)
            )));
        }

        jotta_log(&format!("Created directory: {}", resolved));
        Ok(())
    }

    async fn delete(&mut self, path: &str) -> Result<(), ProviderError> {
        // Soft-delete into Jottacloud Trash (recoverable via View Trash).
        // Hard delete used to fire `?rm=true` / `?rmDir=true` which skipped the
        // recycle bin entirely, unlike OpenDrive/Google Drive, so folders
        // disappeared permanently from AeroFTP. Permanent purge stays on
        // `permanent_delete_from_trash` / `delete_permanent` only (#397).
        self.move_to_trash(path).await
    }

    /// A JFS `mv` (a file) or `mvDir` (a folder) to the new path. What JFS
    /// does with an existing destination is not documented, so the
    /// destination is looked up first and a taken one refused.
    async fn rename(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let resolved_from = self.resolve_path(from);
        let resolved_to = self.resolve_path(to);
        if resolved_from == resolved_to {
            return Ok(());
        }
        if self
            .look_before_moving_onto(&resolved_from, &resolved_to)
            .await?
            .is_some()
        {
            return Err(ProviderError::AlreadyExists(to.to_string()));
        }
        self.move_on_server(&resolved_from, &resolved_to).await
    }

    /// The JFS `mv` without the look, as before the look existed: whatever
    /// JFS does with the file at the destination. Never across types, and
    /// never a folder over a folder: what `mvDir` does onto an existing
    /// folder is not documented (a merge, a refusal, a replacement), and
    /// MEGAcmd refuses the same case. Onto the source itself under another
    /// letter case it is the rename.
    async fn replace(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let resolved_from = self.resolve_path(from);
        let resolved_to = self.resolve_path(to);
        if resolved_from == resolved_to {
            return Ok(());
        }
        let source = self.stat(&resolved_from).await?;
        match self.look_at(&resolved_to).await? {
            JfsLook::Entry(occupant)
                if super::is_the_source_under_another_case(
                    &resolved_from,
                    &resolved_to,
                    &occupant.name,
                ) =>
            {
                return self.rename(from, to).await;
            }
            JfsLook::Entry(occupant) if source.is_dir && occupant.is_dir => {
                return Err(ProviderError::AlreadyExists(format!(
                    "{to} is a folder, and JFS does not document moving a folder over \
                     another: nothing was changed"
                )));
            }
            JfsLook::Entry(occupant) => {
                super::refuse_replace_across_types(to, source.is_dir, occupant.is_dir)?
            }
            JfsLook::IncompleteUpload => {
                return Err(ProviderError::AlreadyExists(format!(
                    "{to}: an upload that has not completed holds the name; delete it, or \
                     upload the file again to complete it"
                )));
            }
            JfsLook::Absent => {}
        }
        self.move_on_server(&resolved_from, &resolved_to).await
    }

    /// No: JFS does not document whether `mv` onto an existing file swaps
    /// the two in one step, so the callers that need atomicity refuse before
    /// they write anything.
    async fn supports_atomic_replace(&mut self) -> Result<bool, ProviderError> {
        Ok(false)
    }

    /// An upload that has not completed is not listed, so stat does not
    /// find it; only the look before a rename or a replace counts it as
    /// holding the name (see [`JottacloudProvider::look_at`]).
    async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
        let resolved = self.resolve_path(path);
        match self.look_at(&resolved).await? {
            JfsLook::Entry(entry) => Ok(*entry),
            JfsLook::Absent | JfsLook::IncompleteUpload => Err(ProviderError::NotFound(resolved)),
        }
    }

    async fn find(&mut self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
        // The search API answers outside the folder or without the hit's real
        // path, and a caller acts on that path.
        super::find_by_walk(self, path, pattern).await
    }

    async fn storage_info(&mut self) -> Result<StorageInfo, ProviderError> {
        let url = format!("{}/account/v1/customer", API_BASE);
        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            return Err(ProviderError::ServerError(
                "Failed to get storage info".to_string(),
            ));
        }

        let customer: CustomerInfo = resp.json().await.map_http_err(|e| {
            ProviderError::ServerError(format!("Parse customer info failed: {}", e))
        })?;

        let used = customer.usage.max(0) as u64;
        let total = customer.quota.max(0) as u64;
        let free = total.saturating_sub(used);

        Ok(StorageInfo {
            used,
            total,
            free,
            versioning_bytes: None,
        })
    }

    async fn create_share_link(
        &mut self,
        _path: &str,
        _options: ShareLinkOptions,
    ) -> Result<ShareLinkResult, ProviderError> {
        Err(ProviderError::NotSupported(
            "share links for Jottacloud are not yet verified against the live API".to_string(),
        ))
    }

    async fn download_to_bytes(&mut self, remote_path: &str) -> Result<Vec<u8>, ProviderError> {
        let resolved = self.resolve_path(remote_path);
        let url = format!("{}?mode=bin", self.jfs_url(&resolved));

        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::TransferFailed(format!(
                "Download {} failed ({}): {}",
                resolved,
                status,
                sanitize_api_error(&body)
            )));
        }

        // H2: Size-limited download to prevent OOM on large files
        super::response_bytes_with_limit(resp, super::MAX_DOWNLOAD_TO_BYTES).await
    }

    async fn rmdir(&mut self, path: &str) -> Result<(), ProviderError> {
        // Round 2 of the 4.2.1 review: the API's delete takes a folder's
        // content along, so a folder that lists anything is refused here and
        // only one that listed empty reaches it.
        self.refuse_non_empty_dir(path).await?;
        self.delete(path).await
    }

    async fn rmdir_recursive(&mut self, path: &str) -> Result<(), ProviderError> {
        // Jottacloud delete with dlDir=true removes recursively
        self.delete(path).await
    }

    async fn delete_permanent(&mut self, path: &str) -> Result<bool, ProviderError> {
        // `delete()` now soft-deletes into Trash (#397). Permanent purge of an
        // already-trashed entry (or a hard wipe when the caller opts in) goes
        // through the trash path with `?rm=true`.
        let basename = path.rsplit('/').next().unwrap_or(path);
        match self.permanent_delete_from_trash(basename).await {
            Ok(()) => Ok(true),
            Err(ProviderError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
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
        // REST API doesn't need keep-alive
        Ok(())
    }

    fn sync_namespace_identity(&self) -> Option<String> {
        (self.connected && !self.username.trim().is_empty()).then(|| {
            serde_json::json!([self.username, self.config.device, self.config.mountpoint])
                .to_string()
        })
    }

    async fn server_info(&mut self) -> Result<String, ProviderError> {
        Ok(format!(
            "Jottacloud: User: {}, Device: {}, Mountpoint: {}",
            self.username, self.config.device, self.config.mountpoint
        ))
    }

    fn supports_find(&self) -> bool {
        true
    }
    fn supports_share_links(&self) -> bool {
        false
    }
    fn supports_versions(&self) -> bool {
        false
    }

    fn transfer_optimization_hints(&self) -> super::TransferOptimizationHints {
        super::TransferOptimizationHints {
            supports_resume_download: true,
            ..Default::default()
        }
    }
}

// ─── Jottacloud-specific methods (trash management) ──────────────────────

impl JottacloudProvider {
    /// Build JFS URL for the trash: `/jfs/{username}/{device}/Trash/{path}`.
    ///
    /// Trash is a **mountpoint of the device**, a sibling of Archive and Sync,
    /// exactly like the mountpoint the profile browses. The URL used to omit
    /// the device segment, which makes JFS read `Trash` as a *device* name: no
    /// such device exists, the request 404s, and `list_trash` reports the 404
    /// as an empty bin, so the trash always looked empty however many items
    /// were in it (#397).
    fn trash_url(&self, path: &str) -> String {
        let clean = path.trim_start_matches('/');
        let user = urlencoding::encode(&self.username);
        let device = urlencoding::encode(&self.config.device);
        if clean.is_empty() {
            format!("{}/{}/{}/{}", JFS_BASE, user, device, TRASH_MOUNTPOINT)
        } else {
            let encoded_path: String = clean
                .split('/')
                .map(|s| {
                    let enc = crate::restricted_chars::encode_leaf(ProviderType::Jottacloud, s);
                    urlencoding::encode(&enc).into_owned()
                })
                .collect::<Vec<_>>()
                .join("/");
            format!(
                "{}/{}/{}/{}/{}",
                JFS_BASE, user, device, TRASH_MOUNTPOINT, encoded_path
            )
        }
    }

    /// Query parameter that deletes a JFS entry.
    ///
    /// The file and the directory forms are *not* interchangeable: firing the
    /// file form at a folder used to take it out of the account without ever
    /// putting it in the recycle bin (#397, "Move to Trash hard-deletes
    /// folders"), which is why the type decides the parameter instead of a
    /// blind retry with the other one.
    fn delete_param(is_dir: bool, permanent: bool) -> &'static str {
        match (is_dir, permanent) {
            (false, false) => "dl",
            (false, true) => "rm",
            (true, false) => "dlDir",
            (true, true) => "rmDir",
        }
    }

    /// Move a file/folder to Jottacloud Trash (soft delete).
    /// POST /jfs/{...}/{path}?dl=true (file) or ?dlDir=true (directory)
    pub async fn move_to_trash(&mut self, path: &str) -> Result<(), ProviderError> {
        // `resolve_path`, not `normalize_path`: a bare name coming from the CLI
        // or the agent must resolve against the working directory, otherwise it
        // silently targets a same-named entry in the account root (#397).
        let resolved = self.resolve_path(path);
        // Ask what it is first (see `delete_param`). An upload that has not
        // completed is a file here: it is not listed, but it holds its name,
        // and `rm` is how that name is freed.
        let is_dir = match self.look_at(&resolved).await? {
            JfsLook::Entry(entry) => entry.is_dir,
            JfsLook::IncompleteUpload => false,
            JfsLook::Absent => return Err(ProviderError::NotFound(resolved)),
        };
        let url = format!(
            "{}?{}=true",
            self.jfs_url(&resolved),
            Self::delete_param(is_dir, false)
        );
        jotta_log(&format!("Moving to trash: {} (dir={})", resolved, is_dir));

        let resp = self.post_command_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Move to trash {} failed ({}): {}",
                resolved,
                status,
                sanitize_api_error(&body)
            )));
        }

        jotta_log(&format!("Moved to trash: {}", resolved));
        Ok(())
    }

    /// List items in Jottacloud Trash.
    /// Trash is at /jfs/{username}/{device}/Trash: it is a mountpoint of the
    /// device, so the device segment is required (see `trash_url`).
    pub async fn list_trash(&mut self) -> Result<Vec<RemoteEntry>, ProviderError> {
        let url = self.trash_url("");
        jotta_log(&format!("Listing trash: {}", url));

        let resp = self.get_with_retry(&url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            if status.as_u16() == 404 {
                return Ok(Vec::new()); // Empty trash
            }
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "List trash failed ({}): {}",
                status,
                sanitize_api_error(&body)
            )));
        }

        let xml = resp.text().await.unwrap_or_default();
        jotta_log(&format!(
            "Trash XML ({} bytes): {}",
            xml.len(),
            &xml[..xml.floor_char_boundary(2000)]
        ));

        // Parse trash listing: include ALL items (even "deleted" ones, since they ARE trash)
        let entries = Self::parse_trash_xml(&xml);
        jotta_log(&format!("Trash: {} items", entries.len()));
        Ok(entries)
    }

    /// File restore URL: rclone's `cphash` on the original mountpoint object.
    /// The Trash listing is a virtual view; GET of the live path still 200s
    /// with a deleted tombstone. `?mv=` against `/Trash/name` 404s;
    /// `?restore=true` against `/Trash/name` and against the original path
    /// both 500 (Ehud, #397).
    fn restore_cphash_url(&self, from_in_trash: &str) -> String {
        format!("{}?cphash=true", self.jfs_url(from_in_trash))
    }

    /// POST `?cphash=true` on the original mountpoint object with the
    /// TOMBSTONE's size/md5/timestamps: rclone's restore of a trashed file.
    /// Callers must source the revision from the tombstone, never from a live
    /// object at the same path (F-652-3). A 2xx answer carries the revived
    /// `<file>` (no `deleted` attribute), so success here is server-confirmed.
    async fn post_cphash_restore(
        &mut self,
        clean_path: &str,
        size: u64,
        md5: &str,
        created: &str,
        modified: &str,
    ) -> Result<(), ProviderError> {
        let url = self.restore_cphash_url(clean_path);
        jotta_log(&format!(
            "Restoring from trash via cphash: {} (size={} md5={})",
            url, size, md5
        ));
        self.refresh_if_needed().await?;
        let request = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header())
            .header(CONTENT_LENGTH, "0")
            .header("JSize", size.to_string())
            .header("JMd5", md5)
            .header("JCreated", created)
            .header("JModified", modified)
            .build()
            .map_err(|e| {
                ProviderError::ConnectionFailed(format!("Build restore request failed: {}", e))
            })?;
        let resp = send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("Restore request failed: {}", e))
            })?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "cphash restore of {} failed ({}): {}",
                clean_path,
                status,
                sanitize_api_error(&body)
            )));
        }
        Ok(())
    }

    /// Name of the first element in a JFS response (`file`, `folder`, …).
    /// A substring test cannot be used: a folder listing contains `<files>`
    /// and a `<file>` child per entry, which made non-empty folders take the
    /// cphash branch with a child's JSize/JMd5.
    fn jfs_root_element(xml: &str) -> Option<String> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut reader = Reader::from_str(xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                    return Some(e.name().as_ref().to_string());
                }
                Ok(Event::Eof) | Err(_) => return None,
                _ => {}
            }
            buf.clear();
        }
    }

    /// True when the root `<file>` carries a non-empty `deleted` attribute.
    /// A live object at the original path 200s without it; using that
    /// object's size/md5 for cphash would restore the wrong bytes (F-652-3).
    fn jfs_root_file_is_tombstone(xml: &str) -> bool {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut reader = Reader::from_str(xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                    if e.name().as_ref() != "file" {
                        return false;
                    }
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == "deleted"
                            && !super::xml_text::attr_value(&attr).is_empty()
                        {
                            return true;
                        }
                    }
                    return false;
                }
                Ok(Event::Eof) | Err(_) => return false,
                _ => {}
            }
            buf.clear();
        }
    }

    /// Relative path under the live mountpoint: strip
    /// `/{user}/{device}/{mount}` from the trash `<abspath>` (the original
    /// parent) and append the entry name. Root-level items stay `/{name}`.
    /// The parent's names are the stored ones, `reports％` for `reports%`:
    /// each is decoded like a listed name, since `jfs_url` encodes the path
    /// again and an encoded name would reach another folder.
    fn trash_relative_path(abspath: &str, name: &str) -> String {
        let parts: Vec<&str> = abspath
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        // 0 user, 1 device, 2 mountpoint, 3… original parent under that mount.
        let parent = if parts.len() > 3 {
            parts[3..]
                .iter()
                .map(|s| crate::restricted_chars::decode_leaf(ProviderType::Jottacloud, s))
                .collect::<Vec<_>>()
                .join("/")
        } else {
            String::new()
        };
        if parent.is_empty() {
            format!("/{name}")
        } else {
            format!("/{parent}/{name}")
        }
    }

    /// size, md5, created, modified from a JFS `<file>` tombstone.
    /// Only the root `<file>`'s `currentRevision` counts: a folder listing
    /// carries child files whose revisions must not leak into cphash.
    fn parse_jfs_file_revision(xml: &str) -> Option<(u64, String, String, String)> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut reader = Reader::from_str(xml);
        // Any character of a scalar can arrive as a reference (`1&#50;3` is
        // 123), in pieces around it: they are joined in `text` and applied,
        // trimmed once, at the element's end tag.
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();
        let mut depth: u32 = 0;
        let mut root_is_file = false;
        let mut in_revision = false;
        let mut tag = String::new();
        let mut text = String::new();
        let mut size: u64 = 0;
        let mut md5 = String::new();
        let mut created = String::new();
        let mut modified = String::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => {
                    depth += 1;
                    let name = e.name().as_ref().to_string();
                    if depth == 1 {
                        root_is_file = name == "file";
                    }
                    if root_is_file && depth == 2 && name == "currentRevision" {
                        in_revision = true;
                    }
                    tag = name;
                    text.clear();
                }
                Ok(Event::End(ref e)) => {
                    if in_revision && e.name().as_ref() == tag {
                        let value = text.trim();
                        match tag.as_str() {
                            "size" => size = value.parse().unwrap_or(0),
                            "md5" => md5 = value.to_string(),
                            "created" if created.is_empty() => created = value.to_string(),
                            "modified" if modified.is_empty() => modified = value.to_string(),
                            _ => {}
                        }
                    }
                    if e.name().as_ref() == "currentRevision" {
                        in_revision = false;
                    }
                    depth = depth.saturating_sub(1);
                    tag.clear();
                    text.clear();
                }
                Ok(Event::Text(ref e)) if in_revision => text.push_str(e.as_ref()),
                Ok(Event::GeneralRef(ref e)) if in_revision => {
                    if let Some(expanded) = super::xml_text::xml_entity_to_str(e.as_ref()) {
                        text.push_str(&expanded);
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        if !root_is_file || md5.is_empty() {
            return None;
        }
        if created.is_empty() {
            created = modified.clone();
        }
        if modified.is_empty() {
            modified = created.clone();
        }
        Some((size, md5, created, modified))
    }

    /// Parse a folder listing (live or tombstoned) into tombstone-aware
    /// children. Unlike `parse_folder_xml` nothing is filtered out: the
    /// restore walk needs the tombstoned entries, each with its own
    /// `currentRevision`: reading size/md5 from here is what keeps cphash
    /// away from a live object at the same path (F-652-3).
    fn parse_folder_tombstone_children(xml: &str) -> Vec<TombstoneChild> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut children = Vec::new();
        let mut reader = Reader::from_str(xml);
        // Names arrive as attributes; the revision scalars are element text,
        // where any character can arrive as a reference (`1&#50;3` is 123, and
        // the size goes into the restore request). Their pieces are joined in
        // `text` and applied, trimmed once, at the element's end tag.
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();

        let mut depth: u32 = 0;
        let mut in_file = false;
        let mut in_revision = false;
        let mut tag = String::new();
        let mut text = String::new();
        let mut cur_name = String::new();
        let mut cur_deleted = false;
        let mut cur_size: u64 = 0;
        let mut cur_md5 = String::new();
        let mut cur_created = String::new();
        let mut cur_modified = String::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => {
                    depth += 1;
                    let name = e.name().as_ref().to_string();
                    // Children live exactly one level below <folders>/<files>.
                    if depth == 3 && name == "folder" {
                        let mut fname = String::new();
                        let mut deleted = false;
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == "name" {
                                fname = crate::restricted_chars::decode_leaf(
                                    ProviderType::Jottacloud,
                                    &super::xml_text::attr_value(&attr),
                                );
                            }
                            if attr.key.as_ref() == "deleted"
                                && !super::xml_text::attr_value(&attr).is_empty()
                            {
                                deleted = true;
                            }
                        }
                        if !fname.is_empty() {
                            children.push(TombstoneChild::Folder {
                                name: fname,
                                deleted,
                            });
                        }
                    } else if depth == 3 && name == "file" {
                        in_file = true;
                        cur_name.clear();
                        cur_deleted = false;
                        cur_size = 0;
                        cur_md5.clear();
                        cur_created.clear();
                        cur_modified.clear();
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == "name" {
                                cur_name = crate::restricted_chars::decode_leaf(
                                    ProviderType::Jottacloud,
                                    &super::xml_text::attr_value(&attr),
                                );
                            }
                            if attr.key.as_ref() == "deleted"
                                && !super::xml_text::attr_value(&attr).is_empty()
                            {
                                cur_deleted = true;
                            }
                        }
                    } else if in_file && depth == 4 && name == "currentRevision" {
                        in_revision = true;
                    }
                    tag = name;
                    text.clear();
                }
                Ok(Event::Empty(ref e)) => {
                    // Live folders arrive as `<folder name="x"/>`.
                    if depth == 2 && e.name().as_ref() == "folder" {
                        let mut fname = String::new();
                        let mut deleted = false;
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == "name" {
                                fname = crate::restricted_chars::decode_leaf(
                                    ProviderType::Jottacloud,
                                    &super::xml_text::attr_value(&attr),
                                );
                            }
                            if attr.key.as_ref() == "deleted"
                                && !super::xml_text::attr_value(&attr).is_empty()
                            {
                                deleted = true;
                            }
                        }
                        if !fname.is_empty() {
                            children.push(TombstoneChild::Folder {
                                name: fname,
                                deleted,
                            });
                        }
                    }
                }
                Ok(Event::End(ref e)) => {
                    if in_revision && e.name().as_ref() == tag {
                        let value = text.trim();
                        match tag.as_str() {
                            "size" => cur_size = value.parse().unwrap_or(0),
                            "md5" => cur_md5 = value.to_string(),
                            "created" if cur_created.is_empty() => cur_created = value.to_string(),
                            "modified" if cur_modified.is_empty() => {
                                cur_modified = value.to_string()
                            }
                            _ => {}
                        }
                    }
                    match e.name().as_ref() {
                        "currentRevision" => in_revision = false,
                        "file" if in_file => {
                            in_file = false;
                            in_revision = false;
                            if !cur_name.is_empty() {
                                let revision = if cur_md5.is_empty() {
                                    None
                                } else {
                                    let c = if cur_created.is_empty() {
                                        cur_modified.clone()
                                    } else {
                                        cur_created.clone()
                                    };
                                    let m = if cur_modified.is_empty() {
                                        cur_created.clone()
                                    } else {
                                        cur_modified.clone()
                                    };
                                    Some((cur_size, cur_md5.clone(), c, m))
                                };
                                children.push(TombstoneChild::File {
                                    name: cur_name.clone(),
                                    deleted: cur_deleted,
                                    revision,
                                });
                            }
                        }
                        _ => {}
                    }
                    depth = depth.saturating_sub(1);
                    tag.clear();
                    text.clear();
                }
                Ok(Event::Text(ref e)) if in_revision => text.push_str(e.as_ref()),
                Ok(Event::GeneralRef(ref e)) if in_revision => {
                    if let Some(expanded) = super::xml_text::xml_entity_to_str(e.as_ref()) {
                        text.push_str(&expanded);
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        children
    }

    /// True when the root `<folder>` carries a non-empty `deleted` attribute.
    fn jfs_root_folder_is_tombstone(xml: &str) -> bool {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut reader = Reader::from_str(xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                    if e.name().as_ref() != "folder" {
                        return false;
                    }
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == "deleted"
                            && !super::xml_text::attr_value(&attr).is_empty()
                        {
                            return true;
                        }
                    }
                    return false;
                }
                Ok(Event::Eof) | Err(_) => return false,
                _ => {}
            }
            buf.clear();
        }
    }

    /// Composed folder restore (#397): no JFS verb restores a directory:
    /// `?restore=true` 500s on both the Trash view and the original path, and
    /// `?mv=`/`?mvDir=` out of Trash 404 because the view is virtual. What
    /// works is reviving each descendant with the primitives that already
    /// carry file restore: walk the original-path tombstone (JFS still serves
    /// the deleted tree, children `deleted`-stamped, revisions intact),
    /// cphash every tombstoned file (JFS revives the ancestor chain along
    /// with it) and mkDir only the directories that stay tombstoned because
    /// no file lives beneath them.
    ///
    /// Partial failure is reported, never hidden: every entry is attempted,
    /// `failed` lists what did not come back, and the caller gets `Err` with
    /// the confirmed counts. Re-running is safe: live children are counted as
    /// `files_already_present`, not restored again, and cphash/mkDir are
    /// server-side no-ops on live objects.
    async fn restore_folder_from_trash(
        &mut self,
        root: &str,
    ) -> Result<TrashRestoreReport, ProviderError> {
        let mut report = TrashRestoreReport::default();
        // dir path -> tombstoned?
        let mut dirs: Vec<(String, bool)> = Vec::new();
        let mut files: Vec<WalkedFile> = Vec::new();

        // Breadth-first so parents are scanned before their children.
        let mut queue = vec![root.to_string()];
        let mut cursor = 0;
        while cursor < queue.len() {
            let dir = queue[cursor].clone();
            cursor += 1;
            let url = self.jfs_url(&dir);
            // A listing that cannot be fetched is a failed entry, not an
            // abort: the rest of the tree is still restorable, and the
            // report must carry everything that did not come back.
            let resp = match self.get_with_retry(&url).await {
                Ok(resp) => resp,
                Err(e) => {
                    report
                        .failed
                        .push(format!("/{}: tombstone listing failed: {}", dir, e));
                    continue;
                }
            };
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                report.failed.push(format!(
                    "/{}: tombstone listing failed ({}): {}",
                    dir,
                    status,
                    sanitize_api_error(&body)
                ));
                continue;
            }
            let xml = resp.text().await.unwrap_or_default();
            let dir_deleted = Self::jfs_root_folder_is_tombstone(&xml);
            dirs.push((dir.clone(), dir_deleted));
            for child in Self::parse_folder_tombstone_children(&xml) {
                match child {
                    // The dir's own GET (when the walk reaches it) records
                    // its tombstone state; recording it here too would count
                    // it twice in the empty-dir pass.
                    TombstoneChild::Folder { name, .. } => {
                        queue.push(format!("{dir}/{name}"));
                    }
                    TombstoneChild::File {
                        name,
                        deleted,
                        revision,
                    } => {
                        files.push(WalkedFile {
                            path: format!("{dir}/{name}"),
                            deleted,
                            revision,
                        });
                    }
                }
            }
        }

        // Files first: each cphash revives its ancestor chain, so directory
        // creation must not run ahead of it.
        for file in &files {
            if !file.deleted {
                // Already live: not our work, never counted as restored.
                report.files_already_present += 1;
                continue;
            }
            let Some((size, md5, created, modified)) = &file.revision else {
                report
                    .failed
                    .push(format!("/{}: tombstone carries no md5/size", file.path));
                continue;
            };
            match self
                .post_cphash_restore(&file.path, *size, md5, created, modified)
                .await
            {
                Ok(()) => report.files_restored += 1,
                Err(e) => report.failed.push(format!("/{}: {e}", file.path)),
            }
        }

        // Directories still tombstoned after the file pass are the ones no
        // file could revive (empty subtrees). mkDir them top-down; the answer
        // must come back without `deleted`, otherwise the dir is a failure,
        // not a silent success.
        let tombstoned_files: Vec<&str> = files
            .iter()
            .filter(|f| f.deleted)
            .map(|f| f.path.as_str())
            .collect();
        let mut empty_dirs: Vec<&String> = dirs
            .iter()
            .filter(|(d, deleted)| {
                *deleted
                    && !tombstoned_files
                        .iter()
                        .any(|f| f.starts_with(&format!("{d}/")))
            })
            .map(|(d, _)| d)
            .collect();
        empty_dirs.sort_by_key(|d| d.matches('/').count());
        for dir in empty_dirs {
            let url = format!("{}?mkDir=true", self.jfs_url(dir));
            match self.post_command_with_retry(&url).await {
                Ok(resp) if resp.status().is_success() => {
                    let body = resp.text().await.unwrap_or_default();
                    if Self::jfs_root_folder_is_tombstone(&body) {
                        report.failed.push(format!(
                            "/{dir}: mkDir answered 2xx but the folder is still tombstoned"
                        ));
                    } else {
                        report.dirs_restored += 1;
                    }
                }
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    report.failed.push(format!(
                        "/{dir}: mkDir failed ({}): {}",
                        status,
                        sanitize_api_error(&body)
                    ));
                }
                Err(e) => report.failed.push(format!("/{dir}: mkDir failed: {e}")),
            }
        }

        if !report.failed.is_empty() {
            return Err(ProviderError::ServerError(format!(
                "Folder restore of /{} incomplete: {} file(s) restored, {} already present, {} empty folder(s) revived; {} failure(s): {}",
                root,
                report.files_restored,
                report.files_already_present,
                report.dirs_restored,
                report.failed.len(),
                report.failed.join("; ")
            )));
        }
        Ok(report)
    }

    /// JFS destination path for a rename that stays inside Trash.
    fn rename_in_trash_dest_jfs(&self, to_clean: &str) -> String {
        let encoded_to: String = to_clean
            .split('/')
            .map(|s| crate::restricted_chars::encode_leaf(ProviderType::Jottacloud, s))
            .collect::<Vec<_>>()
            .join("/");
        format!(
            "/{}/{}/{}/{}",
            self.username, self.config.device, TRASH_MOUNTPOINT, encoded_to
        )
    }

    /// `(file_mv_url, dir_mvdir_url)` for a move whose source lives in Trash.
    /// Directory form has a trailing slash on the source, matching `rename()`
    /// and rclone's Jottacloud backend; without it `mvDir` 404s (#397).
    fn trash_move_urls(&self, from_in_trash: &str, dest_jfs: &str) -> (String, String) {
        let dest_q = urlencoding::encode(dest_jfs);
        let src = self.trash_url(from_in_trash);
        let file_url = format!("{}?mv={}", src, dest_q);
        let dir_src = if src.ends_with('/') {
            src.clone()
        } else {
            format!("{src}/")
        };
        let dir_url = format!("{dir_src}?mvDir={dest_q}");
        (file_url, dir_url)
    }

    /// POST `?mv=`, and only on HTTP 404 retry `?mvDir=` with the trailing
    /// slash. Any other failure is the real error; retrying 500s as a
    /// directory move hid that.
    async fn post_trash_move(
        &mut self,
        file_url: &str,
        dir_url: &str,
    ) -> Result<reqwest::Response, ProviderError> {
        let resp = self.post_command_with_retry(file_url).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            jotta_log(&format!(
                "Trash file-move 404, retrying as dir: {}",
                dir_url
            ));
            return self.post_command_with_retry(dir_url).await;
        }
        Ok(resp)
    }

    /// Restore an item from trash to its original location.
    ///
    /// Files: GET the original-mountpoint tombstone, then POST `?cphash=true`
    /// with JSize/JMd5/JCreated/JModified, which is rclone's restore of a trashed
    /// destination. `?restore=true` 500s on both the Trash view and the
    /// original path; `?mv=` against `/Trash/name` 404s.
    /// Folders: no JFS verb restores a directory (same probes, #397), so the
    /// restore is composed (see `restore_folder_from_trash`).
    ///
    /// The report counts only server-confirmed work; an incomplete folder
    /// restore is an `Err` carrying the confirmed counts, never a quiet
    /// success.
    pub async fn restore_from_trash(
        &mut self,
        path: &str,
    ) -> Result<TrashRestoreReport, ProviderError> {
        let clean = path.trim_start_matches('/');
        let src = self.jfs_url(clean);
        let get = self.get_with_retry(&src).await?;
        if !get.status().is_success() {
            let status = get.status();
            let body = get.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Restore GET tombstone failed ({}): {}",
                status,
                sanitize_api_error(&body)
            )));
        }
        let xml = get.text().await.unwrap_or_default();
        let looks_like_file = Self::jfs_root_element(&xml).as_deref() == Some("file");

        if looks_like_file {
            if !Self::jfs_root_file_is_tombstone(&xml) {
                return Err(ProviderError::ServerError(format!(
                    "Restore refused for {}: original path is a live object, not a deleted tombstone",
                    clean
                )));
            }
            let (size, md5, created, modified) =
                Self::parse_jfs_file_revision(&xml).ok_or_else(|| {
                    ProviderError::ServerError(format!(
                        "Restore tombstone for {} has no md5/size",
                        clean
                    ))
                })?;
            self.post_cphash_restore(clean, size, &md5, &created, &modified)
                .await?;
            jotta_log(&format!("Restored from trash: {}", clean));
            return Ok(TrashRestoreReport {
                files_restored: 1,
                ..Default::default()
            });
        }

        let report = self.restore_folder_from_trash(clean).await?;
        jotta_log(&format!(
            "Restored folder from trash: {} ({} file(s), {} already present, {} empty dir(s))",
            clean, report.files_restored, report.files_already_present, report.dirs_restored
        ));
        Ok(report)
    }

    /// Rename an item that already lives in Trash.
    ///
    /// Regular `rename` posts `?mv=` against the live mountpoint URL, so a
    /// folder that only exists in Trash 404s (#397). Keep the destination
    /// inside the Trash mountpoint.
    pub async fn rename_in_trash(&mut self, from: &str, to: &str) -> Result<(), ProviderError> {
        let from_clean = from.trim_start_matches('/');
        let to_clean = to.trim_start_matches('/');
        let dest = self.rename_in_trash_dest_jfs(to_clean);
        let (file_url, dir_url) = self.trash_move_urls(from_clean, &dest);
        jotta_log(&format!("Rename in trash: {}", file_url));

        let resp = self.post_trash_move(&file_url, &dir_url).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Rename in trash {} → {} failed ({}): {}",
                from_clean,
                to_clean,
                status,
                sanitize_api_error(&body)
            )));
        }
        Ok(())
    }

    /// Permanently delete an item from trash.
    /// POST /jfs/{username}/{device}/Trash/{path}?rm=true (file) or `?rmDir=true` (folder)
    /// Hard-delete form for a trashed FOLDER: `?rmDir=true` on the ORIGINAL
    /// path, not on the Trash view. Measured on 2026-09-01 against a real
    /// account: the Trash view answers 404 to `rm`/`rmDir` because folders are
    /// not addressable there, while this form on the tombstone answers 200 and
    /// the folder is gone from the trash on re-listing. It is the same request
    /// rclone's hard delete sends at a live folder, and it purges a tombstone
    /// as well, which is why `trashed_folder_purge_decision` must run first.
    fn purge_trashed_dir_url(&self, clean: &str) -> String {
        format!(
            "{}?{}=true",
            self.jfs_url(clean),
            Self::delete_param(true, true)
        )
    }

    /// Whether the object at the ORIGINAL path may be purged with the
    /// hard-delete form. Only a root `<folder>` carrying the `deleted` stamp
    /// qualifies: the same POST at a LIVE folder destroys live data, and a
    /// trash manager must never be able to do that through a stale listing or
    /// a name that was re-created after being trashed.
    fn trashed_folder_purge_decision(xml: &str) -> Result<(), &'static str> {
        match Self::jfs_root_element(xml).as_deref() {
            Some("folder") if Self::jfs_root_folder_is_tombstone(xml) => Ok(()),
            Some("folder") => Err(
                "the original path holds a LIVE folder, not a trash tombstone; hard-deleting it from the trash manager would destroy live data",
            ),
            Some("file") => Err("the original path is a file and the file form already failed"),
            _ => Err("the original path did not answer with a folder"),
        }
    }

    /// The Trash view can return 404 for files too (#397 follow-up). The
    /// original-path fallback must never hard-delete a re-created live file.
    fn trashed_entry_purge_param(xml: &str) -> Result<&'static str, &'static str> {
        if Self::jfs_root_element(xml).as_deref() == Some("file") {
            return if Self::jfs_root_file_is_tombstone(xml) {
                Ok("rm")
            } else {
                Err("the original path holds a LIVE file, not a trash tombstone")
            };
        }
        Self::trashed_folder_purge_decision(xml).map(|()| "rmDir")
    }

    /// Permanently delete one trashed entry. Try the Trash view first; it can
    /// return 404 for both files and folders (#397 follow-up). Fall back to
    /// `rm` (file) or `rmDir` (folder) on the original path only after reading
    /// it back and confirming the root object is a deleted tombstone.
    ///
    /// Declared limit: the tombstone check and the delete are two requests,
    /// and JFS offers no conditional delete (no revision or ETag precondition
    /// on `rm`/`rmDir`), so a session that restores or recreates the same name
    /// between them would see its live object purged. The window is one
    /// round trip, the same window every list-then-purge trash manager has
    /// on this provider, and it cannot be closed from the client side. The
    /// check exists so that the ordinary case, a live object that was never
    /// the one selected, is refused rather than deleted.
    pub async fn permanent_delete_from_trash(&mut self, path: &str) -> Result<(), ProviderError> {
        let clean = path.trim_start_matches('/');
        let url = format!(
            "{}?{}=true",
            self.trash_url(clean),
            Self::delete_param(false, true)
        );
        jotta_log(&format!("Permanent delete from trash: {}", url));

        let resp = self.post_command_with_retry(&url).await?;
        if resp.status().is_success() {
            jotta_log(&format!("Permanently deleted from trash: {}", clean));
            return Ok(());
        }
        let file_status = resp.status();
        let file_body = resp.text().await.unwrap_or_default();

        // Read the ORIGINAL path and require a tombstone of the actual type.
        let original = self.jfs_url(clean);
        let get = self.get_with_retry(&original).await?;
        if get.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProviderError::NotFound(format!(
                "{} is neither in the trash ({}: {}) nor at its original path",
                clean,
                file_status,
                sanitize_api_error(&file_body)
            )));
        }
        if !get.status().is_success() {
            let status = get.status();
            let body = get.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Permanent delete failed: reading the original path of {} answered {}: {}",
                clean,
                status,
                sanitize_api_error(&body)
            )));
        }
        let xml = get.text().await.unwrap_or_default();
        let param = Self::trashed_entry_purge_param(&xml).map_err(|reason| {
            ProviderError::ServerError(format!(
                "Permanent delete refused for {}: {}",
                clean, reason
            ))
        })?;

        let purge_url = if param == "rmDir" {
            self.purge_trashed_dir_url(clean)
        } else {
            format!("{original}?{param}=true")
        };
        jotta_log(&format!(
            "Purging trash tombstone via original path: {}",
            purge_url
        ));
        let resp = self.post_command_with_retry(&purge_url).await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(ProviderError::ServerError(format!(
                "Permanent delete failed ({}): {}",
                status,
                sanitize_api_error(&body)
            )));
        }
        jotta_log(&format!("Permanently deleted trash tombstone: {}", clean));
        Ok(())
    }

    /// The counts `purge_trash` reports, or a parse error. A malformed body
    /// must not read as "0 files, 0 folders": that number is shown to the user
    /// as what the server confirmed, and a silent zero would say the trash was
    /// already empty when the answer was in fact unreadable.
    fn parse_purge_trash_counts(body: &str) -> Result<(u64, u64), ProviderError> {
        let counts: serde_json::Value = serde_json::from_str(body).map_err(|e| {
            ProviderError::ParseError(format!(
                "purge_trash answered 200 with a body that is not JSON ({}): {}",
                e,
                sanitize_api_error(body)
            ))
        })?;
        let field = |key: &str| -> Result<u64, ProviderError> {
            counts.get(key).and_then(|v| v.as_u64()).ok_or_else(|| {
                ProviderError::ParseError(format!(
                    "purge_trash answered without a numeric `{}`: {}",
                    key,
                    sanitize_api_error(body)
                ))
            })
        };
        Ok((field("files")?, field("folders")?))
    }

    /// Empty the whole trash: `POST {API_BASE}/files/v1/purge_trash`, the
    /// request behind rclone's `cleanup`. Measured on 2026-09-01: 200 with
    /// `{"files":N,"folders":M}` and the trash re-lists empty. Returns the
    /// counts the server reports, so the caller shows what was confirmed.
    pub async fn empty_trash(&mut self) -> Result<(u64, u64), ProviderError> {
        self.refresh_if_needed().await?;
        let url = format!("{}/files/v1/purge_trash", API_BASE);
        jotta_log(&format!("Emptying trash: {}", url));
        let request = self
            .client
            .post(&url)
            .header(AUTHORIZATION, self.auth_header())
            .header(CONTENT_LENGTH, "0")
            .build()
            .map_err(|e| {
                ProviderError::ConnectionFailed(format!("Build purge_trash request failed: {}", e))
            })?;
        let resp = send_with_retry(&self.client, request, &HttpRetryConfig::default())
            .await
            .map_http_err(|e| {
                ProviderError::ConnectionFailed(format!("purge_trash failed: {}", e))
            })?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(ProviderError::ServerError(format!(
                "Empty trash failed ({}): {}",
                status,
                sanitize_api_error(&body)
            )));
        }
        let (files, folders) = Self::parse_purge_trash_counts(&body)?;
        jotta_log(&format!(
            "Trash emptied: {} file(s), {} folder(s) purged",
            files, folders
        ));
        Ok((files, folders))
    }

    /// Whether this provider supports trash operations.
    #[allow(dead_code)]
    pub fn supports_trash(&self) -> bool {
        true
    }

    /// Parse trash XML listing. Unlike regular listing, we include all items
    /// regardless of deleted status (they ARE trash items).
    fn parse_trash_xml(xml: &str) -> Vec<RemoteEntry> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut entries = Vec::new();
        let mut reader = Reader::from_str(xml);
        // Names arrive as attributes. `<abspath>` is Text + GeneralRef and
        // is accumulated, as given, rather than assigned per chunk: a folder
        // name may end with a space.
        //
        // Trimming is left OFF here on purpose: quick-xml trims every Text
        // EVENT, not the node, so an entity splits `Photos &amp; Videos` into
        // three events whose own edges carry the spaces. Trimming per event
        // welds the pieces into `Photos&Videos`.
        // The revision scalars (`size`, `state`, `modified`) arrive in pieces
        // the same way (`1&#50;3` is three of them), so they are joined in
        // `current_text` and applied, trimmed once, at their end tag.
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();

        let mut depth: u32 = 0;
        let mut root_depth: Option<u32> = None;
        let mut in_folders_section = false;
        let mut folders_section_depth: u32 = 0;
        let mut child_folder_depth: Option<u32> = None;

        let mut in_file = false;
        let mut in_revision = false;
        let mut current_name = String::new();
        let mut current_size: u64 = 0;
        let mut current_modified = String::new();
        let mut current_deleted_at = String::new();
        let mut current_abspath = String::new();
        let mut current_state = String::new();
        let mut current_tag = String::new();
        let mut current_text = String::new();
        let mut pending_folder_name = String::new();
        let mut pending_folder_deleted = String::new();
        let mut pending_folder_abspath = String::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => {
                    let tag = e.name().as_ref().to_string();
                    depth += 1;

                    match tag.as_str() {
                        "folder" | "mountPoint" | "trashcan" if root_depth.is_none() => {
                            root_depth = Some(depth);
                        }
                        "folders"
                            if root_depth == Some(depth - 1) && child_folder_depth.is_none() =>
                        {
                            in_folders_section = true;
                            folders_section_depth = depth;
                        }
                        "folder"
                            if child_folder_depth.is_none()
                                && (in_folders_section
                                    || (root_depth.is_some()
                                        && depth == root_depth.unwrap() + 1)) =>
                        {
                            pending_folder_name.clear();
                            pending_folder_deleted.clear();
                            pending_folder_abspath.clear();
                            for attr in e.attributes().flatten() {
                                if attr.key.as_ref() == "name" {
                                    pending_folder_name = crate::restricted_chars::decode_leaf(
                                        ProviderType::Jottacloud,
                                        &super::xml_text::attr_value(&attr),
                                    );
                                }
                                if attr.key.as_ref() == "deleted" {
                                    pending_folder_deleted =
                                        Self::parse_jotta_time(&super::xml_text::attr_value(&attr));
                                }
                            }
                            child_folder_depth = Some(depth);
                        }
                        "file" if !in_file && child_folder_depth.is_none() => {
                            in_file = true;
                            current_name.clear();
                            current_size = 0;
                            current_modified.clear();
                            current_deleted_at.clear();
                            current_abspath.clear();
                            current_state.clear();
                            for attr in e.attributes().flatten() {
                                if attr.key.as_ref() == "name" {
                                    current_name = crate::restricted_chars::decode_leaf(
                                        ProviderType::Jottacloud,
                                        &super::xml_text::attr_value(&attr),
                                    );
                                }
                                if attr.key.as_ref() == "deleted" {
                                    current_deleted_at =
                                        Self::parse_jotta_time(&super::xml_text::attr_value(&attr));
                                }
                            }
                        }
                        "currentRevision" if in_file => {
                            in_revision = true;
                        }
                        _ => {
                            current_tag = tag;
                            current_text.clear();
                        }
                    }
                }
                Ok(Event::Empty(ref e)) => {
                    let tag = e.name().as_ref().to_string();
                    if tag == "folder"
                        && child_folder_depth.is_none()
                        && (in_folders_section
                            || (root_depth.is_some() && depth == root_depth.unwrap()))
                    {
                        let mut name = String::new();
                        let mut deleted_at = String::new();
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == "name" {
                                name = crate::restricted_chars::decode_leaf(
                                    ProviderType::Jottacloud,
                                    &super::xml_text::attr_value(&attr),
                                );
                            }
                            if attr.key.as_ref() == "deleted" {
                                deleted_at =
                                    Self::parse_jotta_time(&super::xml_text::attr_value(&attr));
                            }
                        }
                        if !name.is_empty() {
                            entries.push(RemoteEntry {
                                name: name.clone(),
                                path: Self::trash_relative_path("", &name),
                                is_dir: true,
                                size: 0,
                                modified: if deleted_at.is_empty() {
                                    None
                                } else {
                                    Some(deleted_at)
                                },
                                permissions: None,
                                owner: None,
                                group: None,
                                is_symlink: false,
                                link_target: None,
                                metadata: HashMap::new(),
                                mime_type: None,
                            });
                        }
                    }
                }
                Ok(Event::End(ref e)) => {
                    let tag = e.name().as_ref().to_string();
                    match tag.as_str() {
                        "folders" if in_folders_section && depth == folders_section_depth => {
                            in_folders_section = false;
                        }
                        "folder" if child_folder_depth == Some(depth) => {
                            if !pending_folder_name.is_empty() {
                                entries.push(RemoteEntry {
                                    name: pending_folder_name.clone(),
                                    path: Self::trash_relative_path(
                                        &pending_folder_abspath,
                                        &pending_folder_name,
                                    ),
                                    is_dir: true,
                                    size: 0,
                                    modified: if pending_folder_deleted.is_empty() {
                                        None
                                    } else {
                                        Some(pending_folder_deleted.clone())
                                    },
                                    permissions: None,
                                    owner: None,
                                    group: None,
                                    is_symlink: false,
                                    link_target: None,
                                    metadata: HashMap::new(),
                                    mime_type: None,
                                });
                            }
                            pending_folder_name.clear();
                            pending_folder_deleted.clear();
                            pending_folder_abspath.clear();
                            child_folder_depth = None;
                        }
                        "file" if in_file => {
                            in_file = false;
                            in_revision = false;
                            // In trash, show all files (not just COMPLETED)
                            if !current_name.is_empty() {
                                let deleted_or_modified = if !current_deleted_at.is_empty() {
                                    Some(current_deleted_at.clone())
                                } else if current_modified.is_empty() {
                                    None
                                } else {
                                    Some(current_modified.clone())
                                };
                                entries.push(RemoteEntry {
                                    name: current_name.clone(),
                                    path: Self::trash_relative_path(
                                        &current_abspath,
                                        &current_name,
                                    ),
                                    is_dir: false,
                                    size: current_size,
                                    modified: deleted_or_modified,
                                    permissions: None,
                                    owner: None,
                                    group: None,
                                    is_symlink: false,
                                    link_target: None,
                                    metadata: HashMap::new(),
                                    mime_type: None,
                                });
                            }
                        }
                        "currentRevision" => {
                            in_revision = false;
                        }
                        // The end of a revision scalar: its pieces are all in.
                        _ if in_revision && in_file && tag == current_tag => {
                            let text = current_text.trim();
                            match current_tag.as_str() {
                                "size" => {
                                    current_size = text.parse().unwrap_or(0);
                                }
                                "state" => {
                                    current_state = text.to_string();
                                }
                                "modified" | "updated" if current_modified.is_empty() => {
                                    current_modified = Self::parse_jotta_time(text);
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                    depth = depth.saturating_sub(1);
                    current_tag.clear();
                    current_text.clear();
                }
                Ok(Event::Text(ref e)) => {
                    if current_tag.as_str() == "abspath" {
                        // Accumulate, do not assign: an `<abspath>` with an
                        // entity arrives as Text + GeneralRef + Text, and
                        // assigning the last chunk silently truncates the
                        // original parent (the shape we just closed).
                        let chunk = e.as_ref();
                        if in_file && !in_revision {
                            current_abspath.push_str(chunk);
                        } else if child_folder_depth == Some(depth.saturating_sub(1)) {
                            pending_folder_abspath.push_str(chunk);
                        }
                    } else if in_revision && in_file && !current_tag.is_empty() {
                        current_text.push_str(e.as_ref());
                    }
                }
                Ok(Event::GeneralRef(ref e)) => {
                    if let Some(ch) = super::xml_text::xml_entity_to_str(e.as_ref()) {
                        if current_tag.as_str() == "abspath" {
                            if in_file && !in_revision {
                                current_abspath.push_str(&ch);
                            } else if child_folder_depth == Some(depth.saturating_sub(1)) {
                                pending_folder_abspath.push_str(&ch);
                            }
                        } else if in_revision && in_file && !current_tag.is_empty() {
                            current_text.push_str(&ch);
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }

        entries
    }
}

/// Whether `connect` may go on to the single-use login token after the
/// persisted refresh chain was tried. A refresh that failed definitely
/// (revoked, expired, no chain) falls back, as it always did. A refresh that
/// got no answer did not fail: its outcome is unknown, and spending the
/// login token on it would burn the one credential that still works if the
/// server comes back. It is returned as the timeout it is. A refresh stopped
/// before its exchange (`ConnectionFailed`) is returned as it is too.
fn refresh_or_login_token(refresh: Result<bool, ProviderError>) -> Result<bool, ProviderError> {
    match refresh {
        Ok(used_refresh) => Ok(used_refresh),
        Err(ProviderError::Timeout) => Err(ProviderError::Timeout),
        // The stored chain could not be checked before its exchange (its
        // deletions unreadable, or the chain changing while it was read):
        // nothing was sent, and the chain is still there for a retry.
        Err(e @ ProviderError::ConnectionFailed(_)) => Err(e),
        Err(_) => Ok(false),
    }
}

/// The error a refused token exchange becomes. The OAuth 2.0 `error` code
/// decides (RFC 6749 section 5.2): `invalid_grant` is a Personal Login Token
/// already spent or expired, since those tokens are single-use. The
/// description next to it is the server's prose and is only shown. #1506
/// row 164.
fn token_exchange_refusal(body: &str) -> ProviderError {
    let code = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
    if code.as_deref() == Some("invalid_grant") {
        return ProviderError::AuthenticationFailed(
            "Login token expired or already used. Generate a new Personal Login Token at jottacloud.com → Settings → Security.".to_string(),
        );
    }
    ProviderError::AuthenticationFailed(format!(
        "Token exchange failed: {}",
        sanitize_api_error(body)
    ))
}

#[cfg(test)]
#[path = "jottacloud_chain_tests.rs"]
mod chain_tests;

#[cfg(test)]
mod tests {
    /// What each path names in a tab opened in a folder, which is what a sync
    /// history of this provider relies on.
    #[test]
    fn an_absolute_path_is_read_from_the_same_place_in_every_opened_folder() {
        let mut provider = test_provider();
        provider.current_path = "/opened".to_string();
        crate::providers::path_resolution_guard::assert_opened_folder(
            crate::providers::ProviderType::Jottacloud,
            "/opened",
            |path| provider.resolve_path(path),
        );
    }

    /// #1506 row 164: the OAuth `error` code decides a spent login token,
    /// whatever language or wording the description is in.
    /// Two accounts hold a Jottacloud refresh chain under one profile id.
    /// The provider is bound to the first (as AeroCloud binds the account
    /// its connection began with); the second account is activated by the
    /// token endpoint itself, while the exchange is in flight. The chain sent
    /// is the first account's, the rotated chain is persisted for the first
    /// account, and the second account's chain is untouched.
    #[test]
    fn a_bound_refresh_exchange_reads_and_persists_the_capturing_account() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::{Arc, Mutex};
        // A process-global vault, session and environment: its own process.
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_bound_refresh_exchange_reads_and_persists_the_capturing_account",
        ) {
            return;
        }

        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-owner-test-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-owner-test-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account");
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        // The endpoint tells the test the exchange arrived, then answers only
        // once the test has switched the account: the switch lands while the
        // exchange is in flight, on the thread that holds the session lock.
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel::<()>();
        let (switched_tx, switched_rx) = tokio::sync::oneshot::channel::<()>();
        let switched_rx = Arc::new(tokio::sync::Mutex::new(Some(switched_rx)));
        let (endpoint, server) = runtime.block_on(async {
            let sent = sent.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |body: String| {
                    let sent = sent.clone();
                    let arrived_tx = arrived_tx.clone();
                    let switched_rx = switched_rx.clone();
                    async move {
                        sent.lock().unwrap().push(body);
                        arrived_tx.send(()).unwrap();
                        if let Some(switched) = switched_rx.lock().await.take() {
                            let _ = switched.await;
                        }
                        axum::Json(serde_json::json!({
                            "access_token": "access-first",
                            "refresh_token": "rotated-first",
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let chain = |token: &str| {
            serde_json::json!({
                "refresh_token": token, "token_endpoint": endpoint, "username": "jotta-user",
            })
            .to_string()
        };
        let key = "jottacloud_refresh_shared";
        for (user, token) in [(first.id, "first-chain"), (second.id, "second-chain")] {
            partitions::store_credential_for_user(
                &store,
                user,
                key,
                "jottacloud_refresh",
                &chain(token),
            )
            .expect("store the account's chain");
        }

        let mut provider = JottacloudProvider::new(JottacloudConfig {
            login_token: SecretString::from(String::new()),
            device: "Jotta".into(),
            mountpoint: "Archive".into(),
            initial_path: None,
        })
        .with_profile_id("shared");
        provider.set_credential_user(Some(first.id));
        let exchange = runtime.spawn(async move {
            let reconnected = provider.try_connect_with_refresh().await;
            (provider, reconnected)
        });
        arrived_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the exchange reached the endpoint");
        partitions::set_active_user(&conn, second.id).expect("switch during the exchange");
        switched_tx.send(()).unwrap();
        let (_provider, reconnected) = runtime.block_on(exchange).unwrap();
        assert!(reconnected.expect("the exchange succeeds"));

        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("refresh_token=first-chain"), "{}", sent[0]);
        assert!(!sent[0].contains("second-chain"));
        let read = |user| {
            partitions::resolve_credential_for_user(&store, user, key)
                .expect("read")
                .map(|value| value.to_string())
                .unwrap_or_default()
        };
        assert!(
            read(first.id).contains("rotated-first"),
            "persisted for the first"
        );
        assert!(
            read(second.id).contains("second-chain"),
            "the second is untouched"
        );
        assert!(!read(second.id).contains("rotated-first"));
        assert_eq!(
            partitions::get_active_user(&conn).unwrap().map(|u| u.id),
            Some(second.id),
            "the switch did happen during the exchange"
        );

        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
        match previous_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(value) => std::env::set_var("AEROFTP_USER_PASSPHRASE", value),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
    }

    /// The bound account is protected and gets locked during the exchange
    /// (the switch clears its session): the rotated chain cannot be written
    /// to its partition. It is not lost with the provider: the next exchange
    /// for that account sends it, and once the account is unlocked again the
    /// chain that exchange rotates to is persisted in its partition.
    #[test]
    fn a_rotation_the_locked_account_could_not_store_survives_until_it_can() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_rotation_the_locked_account_could_not_store_survives_until_it_can",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-locked-test-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-locked-test-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let protected = partitions::create_user(
            &mut conn,
            &root_key,
            "Protected",
            None,
            None,
            Some("protected-passphrase"),
        )
        .expect("create a protected account")
        .id;
        partitions::set_active_user(&conn, protected).expect("activate the protected account");
        partitions::unlock_user(&conn, &root_key, protected, Some("protected-passphrase"))
            .expect("unlock it");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel::<()>();
        let (switched_tx, switched_rx) = tokio::sync::oneshot::channel::<()>();
        let switched_rx = Arc::new(tokio::sync::Mutex::new(Some(switched_rx)));
        let (endpoint, server) = runtime.block_on(async {
            let sent = sent.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |body: String| {
                    let sent = sent.clone();
                    let arrived_tx = arrived_tx.clone();
                    let switched_rx = switched_rx.clone();
                    async move {
                        let call = {
                            let mut sent = sent.lock().unwrap();
                            sent.push(body);
                            sent.len()
                        };
                        if call == 1 {
                            arrived_tx.send(()).unwrap();
                            if let Some(switched) = switched_rx.lock().await.take() {
                                let _ = switched.await;
                            }
                        }
                        axum::Json(serde_json::json!({
                            "access_token": format!("access-{call}"),
                            "refresh_token": format!("rotated-{call}"),
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let key = "jottacloud_refresh_locked";
        partitions::store_credential_for_user(
            &store,
            protected,
            key,
            "jottacloud_refresh",
            &serde_json::json!({
                "refresh_token": "stored-chain", "token_endpoint": endpoint, "username": "jotta-user",
            })
            .to_string(),
        )
        .expect("store the protected account's chain");
        let bound = || {
            let mut provider = JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id("locked");
            provider.set_credential_user(Some(protected));
            provider
        };

        // The first exchange: the switch lands while it is in flight and the
        // protected account's session is cleared, so its partition is locked.
        let mut provider = bound();
        let exchange = runtime.spawn(async move {
            let reconnected = provider.try_connect_with_refresh().await;
            (provider, reconnected)
        });
        arrived_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the exchange reached the endpoint");
        partitions::set_active_user(&conn, first).expect("switch away");
        switched_tx.send(()).unwrap();
        let (provider, reconnected) = runtime.block_on(exchange).unwrap();
        assert!(reconnected.expect("the exchange succeeds"));
        drop(provider);
        let stored = || {
            partitions::open_or_init_cli()
                .and_then(|conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM user_credentials WHERE user_id = ?1 AND credential_id = ?2",
                        rusqlite::params![protected, key],
                        |row| row.get::<_, i64>(0),
                    )
                    .map_err(|e| e.to_string())
                })
                .unwrap()
        };
        assert_eq!(
            stored(),
            1,
            "the stored (consumed) chain is still the only row"
        );
        let base = PENDING_ROTATIONS
            .lock()
            .unwrap()
            .get(&(Some(protected), key.to_string()))
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .and_then(|v| v[PENDING_BASE].as_str().map(str::to_string));
        assert_eq!(
            base.as_deref(),
            Some("stored-chain"),
            "the rotation records the chain its key still holds"
        );

        // D10: back on the account, still locked: the pending rotation is
        // not handed out (the owner-aware read refuses), so nothing is sent.
        partitions::set_active_user(&conn, protected).expect("back to the protected account");
        let mut locked = bound();
        let refused = runtime.block_on(locked.try_connect_with_refresh());
        // An error, not `Ok(false)`: only an error stops `connect` before
        // it falls back to the login token.
        assert!(
            matches!(refused, Err(ProviderError::ConnectionFailed(_))),
            "no exchange while the account is locked, and no fallback: {refused:?}"
        );
        assert_eq!(
            sent.lock().unwrap().len(),
            1,
            "no token request while locked"
        );

        // The account is unlocked again; a new provider for it exchanges the
        // rotated chain, not the consumed one, and persists the next one.
        partitions::unlock_user(&conn, &root_key, protected, Some("protected-passphrase"))
            .expect("unlock it again");
        let mut provider = bound();
        let reconnected = runtime.block_on(provider.try_connect_with_refresh());
        assert!(reconnected.expect("the second exchange succeeds"));
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert!(
            sent[0].contains("refresh_token=stored-chain"),
            "{}",
            sent[0]
        );
        assert!(sent[1].contains("refresh_token=rotated-1"), "{}", sent[1]);
        let persisted = partitions::resolve_credential_for_user(&store, protected, key)
            .unwrap()
            .map(|value| value.to_string())
            .unwrap_or_default();
        assert!(persisted.contains("rotated-2"), "persisted once unlocked");

        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
    }

    /// D11: Jotta refuses a pending rotation (`invalid_grant`): it is dropped
    /// from the cache, so a replacement chain stored for the account
    /// afterwards is the one the next connection submits.
    #[test]
    fn a_refused_pending_rotation_does_not_hide_its_replacement() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_refused_pending_rotation_does_not_hide_its_replacement",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-refused-test-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-refused-test-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let (endpoint, server) = runtime.block_on(async {
            let sent = sent.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |body: String| {
                    let sent = sent.clone();
                    async move {
                        let refused = body.contains("refresh_token=pending-rotation");
                        sent.lock().unwrap().push(body);
                        if refused {
                            return (
                                axum::http::StatusCode::BAD_REQUEST,
                                axum::Json(serde_json::json!({"error": "invalid_grant"})),
                            );
                        }
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "access_token": "access", "refresh_token": "rotated-replacement",
                                "expires_in": 3600,
                            })),
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let chain = |token: &str| {
            serde_json::json!({
                "refresh_token": token, "token_endpoint": endpoint, "username": "jotta-user",
            })
            .to_string()
        };
        let key = "jottacloud_refresh_refused".to_string();
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, key.clone()),
            zeroize::Zeroizing::new(stamped(&chain("pending-rotation"))),
        );
        let bound = || {
            let mut provider = JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id("refused");
            provider.set_credential_user(Some(first));
            provider
        };
        let mut provider = bound();
        let _ = runtime.block_on(provider.try_connect_with_refresh());
        assert!(
            !PENDING_ROTATIONS
                .lock()
                .unwrap()
                .contains_key(&(None, key.clone())),
            "the refused rotation is dropped"
        );
        // A replacement chain is stored for the account; the next
        // connection submits it.
        partitions::store_credential_for_user(
            &store,
            first,
            &key,
            "jottacloud_refresh",
            &chain("replacement"),
        )
        .expect("store the replacement");
        let mut provider = bound();
        assert!(runtime
            .block_on(provider.try_connect_with_refresh())
            .unwrap());
        let sent = sent.lock().unwrap().clone();
        assert!(
            sent[0].contains("refresh_token=pending-rotation"),
            "{}",
            sent[0]
        );
        assert!(
            sent.last().unwrap().contains("refresh_token=replacement"),
            "{sent:?}"
        );
        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
    }

    /// A chain Jotta refuses is dead for everyone: the cleanup that answers
    /// the refusal removes the SAME key from the vault and from the account's
    /// partition row, the two copies a reader prefers in that order. Written
    /// through the typed dual writer and read back through the owner-aware
    /// reader, like production.
    #[test]
    fn a_refused_chain_leaves_neither_the_vault_nor_the_partition_row() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_refused_chain_leaves_neither_the_vault_nor_the_partition_row",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-refused-copies-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-refused-copies-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (endpoint, server) = runtime.block_on(async {
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(|| async move {
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(serde_json::json!({"error": "invalid_grant"})),
                    )
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let chain = serde_json::json!({
            "refresh_token": "refused-chain",
            "token_endpoint": endpoint,
            "username": "jotta-user",
        })
        .to_string();
        let key = "jottacloud_refresh_refusedcopies".to_string();
        // Both copies, written the way the sign-in writes them: the vault
        // entry and the account's partition row.
        store.store(&key, &chain).expect("store the vault copy");
        partitions::store_credential_for_user(&store, first, &key, "jottacloud_refresh", &chain)
            .expect("store the partition copy");

        let mut provider = JottacloudProvider::new(JottacloudConfig {
            login_token: SecretString::from(String::new()),
            device: "Jotta".into(),
            mountpoint: "Archive".into(),
            initial_path: None,
        })
        .with_profile_id("refusedcopies");
        provider.set_credential_user(Some(first));
        let _ = runtime.block_on(provider.try_connect_with_refresh());

        let mut wrong = Vec::new();
        if store.get(&key).is_ok() {
            wrong.push("the vault copy stayed".to_string());
        }
        let row =
            partitions::resolve_credential_for_user(&store, first, &key).expect("read the row");
        if row.is_some() {
            wrong.push("the partition row stayed".to_string());
        }
        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A transient failure is not a refusal: a 503 from the token endpoint
    /// leaves the stored chain in both copies and does not spend the
    /// single-use login token, so the next attempt can still use it.
    #[test]
    fn a_transient_token_failure_keeps_the_stored_chain() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_transient_token_failure_keeps_the_stored_chain",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-transient-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-transient-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (endpoint, server, refreshes, logins) = runtime.block_on(async {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Arc;
            let refreshes = Arc::new(AtomicUsize::new(0));
            let logins = Arc::new(AtomicUsize::new(0));
            let refresh_count = refreshes.clone();
            let login_count = logins.clone();
            let app = axum::Router::new()
                .route(
                    "/token",
                    axum::routing::post(move || {
                        let refresh_count = refresh_count.clone();
                        async move {
                            let call = refresh_count.fetch_add(1, Ordering::SeqCst);
                            if call == 0 {
                                (
                                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                    axum::Json(
                                        serde_json::json!({"error": "temporarily_unavailable"}),
                                    ),
                                )
                            } else {
                                (
                                    axum::http::StatusCode::OK,
                                    axum::Json(serde_json::json!({
                                        "access_token": "access",
                                        "refresh_token": "transient-rotated",
                                        "expires_in": 3600,
                                    })),
                                )
                            }
                        }
                    }),
                )
                .route(
                    "/login",
                    axum::routing::post(move || {
                        let login_count = login_count.clone();
                        async move {
                            login_count.fetch_add(1, Ordering::SeqCst);
                            (
                                axum::http::StatusCode::OK,
                                axum::Json(serde_json::json!({
                                    "access_token": "access",
                                    "refresh_token": "login-rotated",
                                    "expires_in": 3600,
                                })),
                            )
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server, refreshes, logins)
        });
        let chain = serde_json::json!({
            "refresh_token": "transient-chain",
            "token_endpoint": endpoint,
            "username": "jotta-user",
        })
        .to_string();
        let key = "jottacloud_refresh_transient".to_string();
        store.store(&key, &chain).expect("store the vault copy");
        partitions::store_credential_for_user(&store, first, &key, "jottacloud_refresh", &chain)
            .expect("store the partition copy");

        // A non-empty login token whose well-known URL cannot be served:
        // reaching the password grant fails the connection instead of
        // passing silently.
        let login_token = base64::engine::general_purpose::STANDARD.encode(
            serde_json::json!({
                "username": "jotta-user",
                "auth_token": "login-secret",
                "wellKnownLink": "https://127.0.0.1:9/well-known",
            })
            .to_string(),
        );
        let mut provider = JottacloudProvider::new(JottacloudConfig {
            login_token: SecretString::from(login_token),
            device: "Jotta".into(),
            mountpoint: "Archive".into(),
            initial_path: None,
        })
        .with_profile_id("transient");
        provider.set_credential_user(Some(first));

        // The connect decision `connect` makes at its refresh step: a
        // transient failure propagates and the login token is not spent.
        let first_try =
            refresh_or_login_token(runtime.block_on(provider.try_connect_with_refresh()));
        assert!(
            matches!(first_try, Err(ProviderError::ConnectionFailed(_))),
            "a 503 is a connection error, not a dead chain: {first_try:?}"
        );
        assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(logins.load(std::sync::atomic::Ordering::SeqCst), 0);
        let mut wrong = Vec::new();
        if store.get(&key).is_err() {
            wrong.push("the vault copy was removed".to_string());
        }
        let row =
            partitions::resolve_credential_for_user(&store, first, &key).expect("read the row");
        if row.is_none() {
            wrong.push("the partition row was removed".to_string());
        }

        let second_try =
            refresh_or_login_token(runtime.block_on(provider.try_connect_with_refresh()));
        assert!(
            matches!(second_try, Ok(true)),
            "the retry refreshes the kept chain: {second_try:?}"
        );
        assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            logins.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the single-use login token was spent on a transient failure"
        );

        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A copy that still holds the token the pending rotation's exchange
    /// consumed missed the write: it was not written from outside. The
    /// rotation is not dropped for it and its live chain is handed out,
    /// never the spent token.
    #[test]
    fn a_vault_copy_holding_the_consumed_predecessor_gets_the_pending_chain() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_vault_copy_holding_the_consumed_predecessor_gets_the_pending_chain",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-consumed-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-consumed-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let (endpoint, server) = runtime.block_on(async {
            let sent = sent.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |body: String| {
                    let sent = sent.clone();
                    async move {
                        sent.lock().unwrap().push(body);
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "access_token": "access", "refresh_token": "rotated-live",
                                "expires_in": 3600,
                            })),
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let chain = |token: &str| {
            serde_json::json!({
                "refresh_token": token, "token_endpoint": endpoint, "username": "jotta-user",
            })
            .to_string()
        };
        let key = "jottacloud_refresh_consumed".to_string();
        // The vault still holds B, the token the rotation's exchange sent;
        // the pending rotation continues the chain on base A and produced C.
        store
            .store(&key, &chain("consumed-b"))
            .expect("store the vault copy");
        let mut filed: serde_json::Value =
            serde_json::from_str(&chain("live-c")).expect("pending chain");
        filed[PENDING_BASE] = "base-a".into();
        filed[PENDING_CONSUMED] = "consumed-b".into();
        filed[PENDING_GEN] = 0.into();
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, key.clone()),
            zeroize::Zeroizing::new(filed.to_string()),
        );
        let mut provider = JottacloudProvider::new(JottacloudConfig {
            login_token: SecretString::from(String::new()),
            device: "Jotta".into(),
            mountpoint: "Archive".into(),
            initial_path: None,
        })
        .with_profile_id("consumed");
        provider.set_credential_user(Some(first));
        let _ = runtime.block_on(provider.try_connect_with_refresh());

        let sent = sent.lock().unwrap().clone();
        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
        assert!(
            sent.iter()
                .any(|body| body.contains("refresh_token=live-c")),
            "the pending chain is handed out, not the spent token: {sent:?}"
        );
        assert!(
            sent.iter()
                .all(|body| !body.contains("refresh_token=consumed-b")),
            "the consumed predecessor is never exchanged: {sent:?}"
        );
    }

    use crate::credential_store::CredentialStore;
    use std::sync::{Arc, Mutex};

    /// Fixture shared by the refused-exchange tests below: a vault open in
    /// master mode, a partition, and a token endpoint that records every
    /// exchange's body and answers `invalid_grant`. With `gate`, the answer
    /// waits for the returned sender, and every request reports itself on
    /// the returned receiver first, so the test can write while the
    /// exchange is in flight.
    struct RefusedEndpoint {
        endpoint: String,
        server: tokio::task::JoinHandle<()>,
        sent: Arc<Mutex<Vec<String>>>,
        runtime: tokio::runtime::Runtime,
        store: CredentialStore,
        _temporary: tempfile::TempDir,
        _partition: crate::user_partitions::TestLock,
        _env: std::sync::MutexGuard<'static, ()>,
    }

    impl RefusedEndpoint {
        fn new(
            gate: bool,
        ) -> (
            Self,
            Option<tokio::sync::oneshot::Sender<()>>,
            tokio::sync::mpsc::Receiver<()>,
        ) {
            let env = crate::test_env::lock();
            let partition = crate::user_partitions::test_lock();
            let temporary = tempfile::TempDir::new().expect("temporary config");
            std::env::set_var("XDG_CONFIG_HOME", temporary.path());
            std::env::remove_var("AEROFTP_USER_PASSPHRASE");
            CredentialStore::clear_cache();
            CredentialStore::bootstrap_master_password("jotta-refused-pass").expect("bootstrap");
            CredentialStore::unlock_with_master("jotta-refused-pass", None).expect("unlock");
            let store = CredentialStore::from_cache().expect("cached vault");
            crate::user_partitions::init_or_migrate_cli(&store).expect("init partitions");
            let _ = crate::user_partitions::open_or_init_cli().expect("partition DB");
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let sent = Arc::new(Mutex::new(Vec::<String>::new()));
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let release_rx = Arc::new(Mutex::new(gate.then_some(release_rx)));
            let (arrived_tx, arrived_rx) = tokio::sync::mpsc::channel::<()>(8);
            let (endpoint, server) = runtime.block_on(async {
                let sent = sent.clone();
                let app = axum::Router::new().route(
                    "/token",
                    axum::routing::post(move |body: String| {
                        let sent = sent.clone();
                        let arrived_tx = arrived_tx.clone();
                        let release_rx = release_rx.clone();
                        async move {
                            sent.lock().unwrap().push(body);
                            let _ = arrived_tx.send(()).await;
                            let gate = release_rx.lock().unwrap().take();
                            if let Some(rx) = gate {
                                let _ = rx.await;
                            }
                            (
                                axum::http::StatusCode::BAD_REQUEST,
                                axum::Json(serde_json::json!({"error": "invalid_grant"})),
                            )
                        }
                    }),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                (endpoint, server)
            });
            (
                Self {
                    endpoint,
                    server,
                    sent,
                    runtime,
                    store,
                    _temporary: temporary,
                    _partition: partition,
                    _env: env,
                },
                gate.then_some(release_tx),
                arrived_rx,
            )
        }

        fn chain(&self, token: &str) -> String {
            serde_json::json!({
                "refresh_token": token, "token_endpoint": self.endpoint,
                "username": "jotta-user",
            })
            .to_string()
        }

        /// The refresh token the vault holds under `key` (empty for none).
        fn stored(&self, key: &str) -> String {
            stored_refresh_token(self.store.get(key).ok().as_deref())
        }

        fn pending(&self, key: &str) -> bool {
            PENDING_ROTATIONS
                .lock()
                .unwrap()
                .contains_key(&(None, key.to_string()))
        }

        /// A legacy-scope provider of `profile`: what a reader of the shared
        /// vault binds, whose refused chain is cleaned from the vault copy.
        fn provider(&self, profile: &str) -> JottacloudProvider {
            let mut provider = JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id(profile);
            provider.set_credential_user(Some(crate::user_partitions::LEGACY_ONLY_ACCOUNT));
            provider
        }

        fn finish(&self) {
            self.server.abort();
        }
    }

    /// Jotta refuses the token a pending rotation's exchange submitted while
    /// the key still stores the chain that rotation continues: the pending
    /// entry goes, and the stored predecessor stays. Red while the cleanup
    /// compares copies with the stored token instead of the sent one: it
    /// would delete the stored chain as if it were the refused one.
    #[test]
    fn a_refused_rotation_leaves_the_stored_chain_it_was_not_sent_from() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_refused_rotation_leaves_the_stored_chain_it_was_not_sent_from",
        ) {
            return;
        }
        let (endpoint, _release, _arrived) = RefusedEndpoint::new(false);
        let key = "jottacloud_refresh_refusedkept".to_string();
        // The stored chain A continues into the pending rotation's B: the
        // exchange submits B, Jotta refuses it.
        endpoint
            .store
            .store(&key, &endpoint.chain("stored-a"))
            .unwrap();
        let mut filed: serde_json::Value = serde_json::from_str(&endpoint.chain("sent-b")).unwrap();
        filed[PENDING_BASE] = "stored-a".into();
        filed[PENDING_GEN] = 0.into();
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, key.clone()),
            zeroize::Zeroizing::new(filed.to_string()),
        );
        let mut provider = endpoint.provider("refusedkept");
        let _ = endpoint
            .runtime
            .block_on(provider.try_connect_with_refresh());

        let mut failures = Vec::new();
        let sent = endpoint.sent.lock().unwrap().clone();
        if !sent
            .iter()
            .any(|body| body.contains("refresh_token=sent-b"))
        {
            failures.push(format!("the pending chain was not exchanged: {sent:?}"));
        }
        if endpoint.stored(&key) != "stored-a" {
            failures.push(format!(
                "the stored predecessor is gone: {:?}",
                endpoint.stored(&key)
            ));
        }
        if endpoint.pending(&key) {
            failures.push("the refused rotation is still pending".to_string());
        }
        endpoint.finish();
        PENDING_ROTATIONS.lock().unwrap().clear();
        CredentialStore::clear_cache();
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// The same refusal, but the key is rewritten while the exchange is in
    /// flight: a repair of the stored chain's endpoint under its unchanged
    /// token lands before the `invalid_grant` answer. That copy holds the
    /// stored token, not the sent one, so it is not the refused chain and
    /// stays. Red while the cleanup compares with the stored token: it
    /// would delete the repair as if it were the refused chain.
    #[test]
    fn a_chain_saved_before_the_refusal_is_not_the_refused_one() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_chain_saved_before_the_refusal_is_not_the_refused_one",
        ) {
            return;
        }
        let (endpoint, release, mut arrived) = RefusedEndpoint::new(true);
        let key = "jottacloud_refresh_savedmid".to_string();
        endpoint
            .store
            .store(&key, &endpoint.chain("stored-a"))
            .unwrap();
        let mut filed: serde_json::Value = serde_json::from_str(&endpoint.chain("sent-b")).unwrap();
        filed[PENDING_BASE] = "stored-a".into();
        filed[PENDING_GEN] = 0.into();
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, key.clone()),
            zeroize::Zeroizing::new(filed.to_string()),
        );
        let runtime = &endpoint.runtime;
        let key_in_flight = key.clone();
        let chain_a_repaired = {
            let mut chain: serde_json::Value =
                serde_json::from_str(&endpoint.chain("stored-a")).unwrap();
            chain["note"] = "repaired".into();
            chain.to_string()
        };
        runtime.block_on(async move {
            let mut provider = JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id("savedmid");
            provider.set_credential_user(Some(crate::user_partitions::LEGACY_ONLY_ACCOUNT));
            let connect = tokio::spawn(async move { provider.try_connect_with_refresh().await });
            // The exchange is in flight: the repair lands, then the refusal.
            // A connect that never reaches the endpoint fails the asserts
            // below, not this wait.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), arrived.recv()).await;
            CredentialStore::from_cache()
                .unwrap()
                .store(&key_in_flight, &chain_a_repaired)
                .unwrap();
            let _ = release.unwrap().send(());
            let _ = tokio::time::timeout(std::time::Duration::from_secs(20), connect).await;
        });

        let mut failures = Vec::new();
        if endpoint.stored(&key) != "stored-a" {
            failures.push(format!(
                "the chain saved before the refusal is gone: {:?}",
                endpoint.stored(&key)
            ));
        }
        if endpoint.pending(&key) {
            failures.push("the refused rotation is still pending".to_string());
        }
        endpoint.finish();
        PENDING_ROTATIONS.lock().unwrap().clear();
        CredentialStore::clear_cache();
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// A pending rotation's JSON as a connection that began with no deletion
    /// of its key files it ([`PENDING_GEN`]; test only).
    pub(super) fn stamped(json: &str) -> String {
        let mut chain: serde_json::Value = serde_json::from_str(json).unwrap();
        chain[PENDING_GEN] = 0.into();
        chain.to_string()
    }

    /// How many OIDC discoveries a login sent (test only).
    pub(super) static DISCOVERIES: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    /// The owner-aware read refuses (test only).
    pub(super) static READ_REFUSED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    /// A chain imported into a key after a rotation read it and before the
    /// rotation writes it (test only): `(key, chain, user)`, taken once,
    /// into that user's partition row, or the vault for `None`.
    pub(super) static IMPORT_BEFORE_WRITE: std::sync::Mutex<Option<(String, String, Option<i64>)>> =
        std::sync::Mutex::new(None);

    pub(super) fn before_rotation_write(account: &str) {
        super::chain_tests::around_rotation_write(super::chain_tests::Around::BeforeWrite, account);
        let mut import = IMPORT_BEFORE_WRITE.lock().unwrap();
        if import.as_ref().is_some_and(|(key, _, _)| key == account) {
            let (key, chain, user) = import.take().unwrap();
            let store = crate::credential_store::CredentialStore::from_cache().unwrap();
            match user {
                Some(user) => crate::user_partitions::store_imported_credential_for_user(
                    &store,
                    user,
                    &key,
                    Some("jottacloud_refresh"),
                    &chain,
                )
                .unwrap(),
                None => store.store(&key, &chain).unwrap(),
            }
        }
    }

    /// A key rewritten with the same refresh token in other bytes before
    /// every conditional write to it (test only): `(key, user)`, until cleared.
    pub(super) static REWRITE_EACH_ATTEMPT: std::sync::Mutex<Option<String>> =
        std::sync::Mutex::new(None);
    /// What a keystore restore leaves before every conditional write to a
    /// key (test only): `(key, locked, bound)`, until cleared. The profile
    /// tags of `locked` turn pending and the alignment marker of `bound`
    /// (not the account active after the import) is reset, as
    /// `realign_private_tokens_after_restore` resets it: a row the refresh
    /// read as readable is withheld when it is written.
    pub(super) static RESTORED_BEFORE_ATTEMPT: std::sync::Mutex<Option<(String, i64, i64)>> =
        std::sync::Mutex::new(None);

    pub(super) fn before_each_attempt(account: &str) {
        let restored = RESTORED_BEFORE_ATTEMPT.lock().unwrap().clone();
        if let Some((_, locked, bound)) = restored.filter(|(key, _, _)| key == account) {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO global_state(key, value, updated_at) VALUES (?1, '1', 0)",
                rusqlite::params![format!("profile_tags_pending_{locked}")],
            )
            .unwrap();
            conn.execute(
                "DELETE FROM global_state WHERE key = ?1",
                rusqlite::params![format!("private_tokens_aligned_{bound}")],
            )
            .unwrap();
        }
        if REWRITE_EACH_ATTEMPT.lock().unwrap().as_deref() != Some(account) {
            return;
        }
        let store = crate::credential_store::CredentialStore::from_cache().unwrap();
        let mut chain: serde_json::Value =
            serde_json::from_str(&store.get(account).unwrap()).unwrap();
        let n = chain["note"].as_u64().unwrap_or(0) + 1;
        chain["note"] = n.into();
        store.store(account, &chain.to_string()).unwrap();
    }

    /// A rotation filed over the one a load has just read, before it reads
    /// the key (test only): `(owner, key, chain)`, taken once.
    pub(super) static FILED_AFTER_PENDING_READ: std::sync::Mutex<
        Option<(Option<i64>, String, String)>,
    > = std::sync::Mutex::new(None);

    pub(super) fn after_pending_read(owner: Option<i64>, account: &str) {
        let mut filed = FILED_AFTER_PENDING_READ.lock().unwrap();
        if filed
            .as_ref()
            .is_some_and(|(o, key, _)| *o == owner && key == account)
        {
            let (owner, key, chain) = filed.take().unwrap();
            PENDING_ROTATIONS
                .lock()
                .unwrap()
                .insert((owner, key), zeroize::Zeroizing::new(chain));
        }
    }

    /// What a rotation leaves alone, and what it knows is its own: a pending
    /// rotation over a key with no chain is still read; a chain imported into
    /// the profile's key while the singleton's chain is exchanged is not
    /// written over; a rotation another connection filed over an import
    /// stays; a chain imported between the rotation's read and its write is
    /// not written over; a key that cannot be read is not written.
    #[test]
    fn a_rotation_keeps_what_others_filed_and_knows_its_own_writes() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::atomic::Ordering::SeqCst;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_rotation_keeps_what_others_filed_and_knows_its_own_writes",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-own-test-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-own-test-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // A chain to import into a key while an exchange is in flight.
        let import_during: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
        let calls = Arc::new(Mutex::new(0usize));
        let (endpoint, server) = runtime.block_on(async {
            let import_during = import_during.clone();
            let calls = calls.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |_body: String| {
                    let import_during = import_during.clone();
                    let calls = calls.clone();
                    async move {
                        if let Some((key, json)) = import_during.lock().unwrap().take() {
                            let store = CredentialStore::from_cache().unwrap();
                            partitions::store_imported_credential_for_user(
                                &store,
                                first,
                                &key,
                                Some("jottacloud_refresh"),
                                &json,
                            )
                            .expect("import during the exchange");
                        }
                        let call = {
                            let mut calls = calls.lock().unwrap();
                            *calls += 1;
                            *calls
                        };
                        axum::Json(serde_json::json!({
                            "access_token": format!("access-{call}"),
                            "refresh_token": format!("rotated-{call}"),
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let chain = |token: &str| {
            serde_json::json!({
                "refresh_token": token, "token_endpoint": endpoint, "username": "jotta-user",
            })
            .to_string()
        };
        let stored = |key: &str| {
            partitions::resolve_credential_for_user(&store, first, key)
                .unwrap()
                .map(|value| value.to_string())
                .unwrap_or_default()
        };
        let pending_of = |key: &str| {
            PENDING_ROTATIONS
                .lock()
                .unwrap()
                .get(&(None, key.to_string()))
                .map(|json| json.to_string())
        };
        let bound = |profile: &str| {
            let mut provider = JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id(profile);
            provider.set_credential_user(Some(first));
            provider
        };

        // A pending rotation over a key with no chain is still that key's chain.
        let absent = "jottacloud_refresh_absent";
        let mut filed: serde_json::Value = serde_json::from_str(&chain("pending-absent")).unwrap();
        filed[PENDING_BASE] = "consumed".into();
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, absent.to_string()),
            zeroize::Zeroizing::new(stamped(&filed.to_string())),
        );
        let absent_loaded = JottacloudProvider::load_refresh_chain(Some(first), Some(None), absent)
            .chain()
            .map(|((rt, _, _), _)| rt);

        // A rotation filed over that one after the load read it, and before
        // it read the key: the load reads the newer one, not the token the
        // newer rotation consumed.
        let mut newer: serde_json::Value = serde_json::from_str(&chain("pending-newer")).unwrap();
        newer[PENDING_BASE] = "consumed".into();
        *FILED_AFTER_PENDING_READ.lock().unwrap() =
            Some((None, absent.to_string(), stamped(&newer.to_string())));
        let newer_loaded = JottacloudProvider::load_refresh_chain(Some(first), Some(None), absent)
            .chain()
            .map(|((rt, _, _), _)| rt);
        PENDING_ROTATIONS
            .lock()
            .unwrap()
            .remove(&(None, absent.to_string()));

        // The profile's key is empty and the singleton's chain is exchanged;
        // a chain imported into the profile's key meanwhile stays.
        let own = "jottacloud_refresh_single";
        store
            .store("jottacloud_refresh", &chain("singleton-chain"))
            .unwrap();
        *import_during.lock().unwrap() = Some((own.to_string(), chain("imported-own")));
        let mut live = bound("single");
        assert!(runtime.block_on(live.try_connect_with_refresh()).unwrap());
        let own_after_connect = stored(own);
        let singleton_after_connect = store.get("jottacloud_refresh").unwrap_or_default();

        // Another connection consumed that import and filed its successor:
        // this connection's next rotation leaves it there.
        let mut successor: serde_json::Value =
            serde_json::from_str(&chain("successor-of-import")).unwrap();
        successor[PENDING_BASE] = "imported-own".into();
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, own.to_string()),
            zeroize::Zeroizing::new(stamped(&successor.to_string())),
        );
        live.token_expiry = Instant::now();
        runtime.block_on(live.refresh_if_needed()).expect("refresh");
        let successor_kept = pending_of(own) == Some(stamped(&successor.to_string()));
        drop(live);

        // A chain imported after the rotation read the key and before it
        // wrote: the write finds the key changed and leaves the import, and
        // no rotation is filed over it.
        let half = "jottacloud_refresh_half";
        store.store(half, &chain("half-a")).unwrap();
        let mut halfway = bound("half");
        assert!(runtime
            .block_on(halfway.try_connect_with_refresh())
            .unwrap());
        *IMPORT_BEFORE_WRITE.lock().unwrap() =
            Some((half.to_string(), chain("imported-between"), None));
        halfway.token_expiry = Instant::now();
        runtime
            .block_on(halfway.refresh_if_needed())
            .expect("refresh");
        let half_after = stored(half);
        let raced_pending = pending_of(half).is_some();

        // A key that cannot be read is not written.
        READ_REFUSED.store(true, SeqCst);
        halfway.token_expiry = Instant::now();
        runtime
            .block_on(halfway.refresh_if_needed())
            .expect("refresh");
        READ_REFUSED.store(false, SeqCst);
        let half_after_refused = stored(half);
        let refused_pending = pending_of(half).is_some();
        drop(halfway);

        // The same race over a chain the account's partition holds: the
        // write compares the row, and leaves the import there.
        let row = "jottacloud_refresh_row";
        partitions::store_imported_credential_for_user(
            &store,
            first,
            row,
            Some("jottacloud_refresh"),
            &chain("row-a"),
        )
        .unwrap();
        let mut rowed = bound("row");
        assert!(runtime.block_on(rowed.try_connect_with_refresh()).unwrap());
        let row_connected = stored(row);
        *IMPORT_BEFORE_WRITE.lock().unwrap() =
            Some((row.to_string(), chain("row-imported"), Some(first)));
        rowed.token_expiry = Instant::now();
        runtime
            .block_on(rowed.refresh_if_needed())
            .expect("refresh");
        let row_after = stored(row);
        let row_vault = store.get(row).unwrap_or_default();
        let row_pending = pending_of(row).is_some();
        drop(rowed);

        server.abort();
        drop(runtime);
        PENDING_ROTATIONS.lock().unwrap().clear();
        CredentialStore::clear_cache();
        assert_eq!(absent_loaded.as_deref(), Some("pending-absent"));
        assert_eq!(newer_loaded.as_deref(), Some("pending-newer"));
        assert!(row_connected.contains("rotated-"), "{row_connected}");
        assert!(row_after.contains("row-imported"), "{row_after}");
        // The import writes the vault copy too; the rotation writes neither.
        assert!(row_vault.contains("row-imported"), "{row_vault}");
        assert!(!row_pending, "nothing is filed over the import");

        assert!(
            own_after_connect.contains("imported-own"),
            "{own_after_connect}"
        );
        assert!(
            singleton_after_connect.contains("rotated-1"),
            "{singleton_after_connect}"
        );
        assert!(successor_kept, "{:?}", pending_of(own));
        assert!(half_after.contains("imported-between"), "{half_after}");
        assert!(!raced_pending, "nothing is filed over the import");
        assert_eq!(half_after_refused, half_after);
        assert!(
            refused_pending,
            "the unwritten rotation is kept for the process"
        );
    }

    /// What a rotation writes and keeps is only what it can tell apart: a
    /// rotation pending for another connection is not filed over, its own
    /// is; a key whose baseline was never read is not written; a login
    /// knows the keys before its exchange and leaves the chain it was
    /// loaded from; a copy rewritten with the same token is written over;
    /// a deletion by another process drops a pending rotation; a write to
    /// one copy of the legacy owner's chain carries the other copy while it
    /// holds the same chain, and leaves it when it holds another.
    #[test]
    fn a_rotation_writes_and_keeps_only_what_it_can_tell_apart() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::atomic::Ordering::SeqCst;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_rotation_writes_and_keeps_only_what_it_can_tell_apart",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-tell-test-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-tell-test-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let calls = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        let (endpoint, server) = runtime.block_on(async {
            let calls = calls.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |_body: String| {
                    let calls = calls.clone();
                    async move {
                        let call = {
                            let mut calls = calls.lock().unwrap();
                            *calls += 1;
                            *calls
                        };
                        axum::Json(serde_json::json!({
                            "access_token": format!("access-{call}"),
                            "refresh_token": format!("rotated-{call}"),
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let chain = |token: &str| {
            serde_json::json!({
                "refresh_token": token, "token_endpoint": endpoint, "username": "jotta-user",
            })
            .to_string()
        };
        let token_of = |json: &str| stored_refresh_token(Some(json));
        let stored = |key: &str| {
            partitions::resolve_credential_for_user(&store, first, key)
                .unwrap()
                .map(|value| value.to_string())
                .unwrap_or_default()
        };
        let owner = chain_owner(Some(first)).expect("owner");
        let pending_of = |key: &str| {
            PENDING_ROTATIONS
                .lock()
                .unwrap()
                .get(&(owner, key.to_string()))
                .map(|json| json.to_string())
        };
        let bound = |profile: &str| {
            let mut provider = JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id(profile);
            provider.set_credential_user(Some(first));
            provider
        };

        // Refused writes file the rotation; the next one continues it.
        let filed = "jottacloud_refresh_filed";
        store.store(filed, &chain("filed-a")).unwrap();
        let mut filing = bound("filed");
        assert!(runtime.block_on(filing.try_connect_with_refresh()).unwrap());
        READ_REFUSED.store(true, SeqCst);
        filing.token_expiry = Instant::now();
        runtime
            .block_on(filing.refresh_if_needed())
            .expect("refresh");
        let first_filed = pending_of(filed).map(|json| token_of(&json));
        let filed_count = pending_of(filed).and_then(|json| {
            serde_json::from_str::<serde_json::Value>(&json).unwrap()[PENDING_GEN].as_u64()
        });
        filing.token_expiry = Instant::now();
        runtime
            .block_on(filing.refresh_if_needed())
            .expect("refresh");
        let second_filed = pending_of(filed).map(|json| token_of(&json));
        // Another connection's successor filed there is not written over.
        let mut other: serde_json::Value = serde_json::from_str(&chain("other-live")).unwrap();
        other[PENDING_BASE] = "filed-a".into();
        PENDING_ROTATIONS.lock().unwrap().insert(
            (owner, filed.to_string()),
            zeroize::Zeroizing::new(stamped(&other.to_string())),
        );
        filing.token_expiry = Instant::now();
        runtime
            .block_on(filing.refresh_if_needed())
            .expect("refresh");
        READ_REFUSED.store(false, SeqCst);
        let other_kept = pending_of(filed) == Some(stamped(&other.to_string()));
        drop(filing);
        PENDING_ROTATIONS.lock().unwrap().clear();

        // The profile's key could not be read when the connection began: a
        // chain imported there later is not written over.
        let nobase = "jottacloud_refresh_nobase";
        store
            .store("jottacloud_refresh", &chain("singleton-nobase"))
            .unwrap();
        READ_REFUSED.store(true, SeqCst);
        let mut blind = bound("nobase");
        assert!(runtime.block_on(blind.try_connect_with_refresh()).unwrap());
        READ_REFUSED.store(false, SeqCst);
        store.store(nobase, &chain("imported-nobase")).unwrap();
        blind.token_expiry = Instant::now();
        runtime
            .block_on(blind.refresh_if_needed())
            .expect("refresh");
        let nobase_after = stored(nobase);
        let singleton_written = token_of(&store.get("jottacloud_refresh").unwrap_or_default());
        // The rotation kept for the profile's key has no base: the chain
        // imported there is what a reconnect sends.
        let nobase_pending = pending_of(nobase).is_some();
        let nobase_loaded =
            JottacloudProvider::load_refresh_chain(Some(first), Some(owner), nobase)
                .chain()
                .map(|((rt, _, _), _)| rt);
        drop(blind);
        PENDING_ROTATIONS.lock().unwrap().clear();

        // A login reads the keys before its exchange: a chain imported into
        // one meanwhile stays, an empty one gets the login's chain, and the
        // key an earlier chain was loaded from is not written.
        let login_key = "jottacloud_refresh_login";
        let vacant_key = "jottacloud_refresh_vacant";
        store
            .store("jottacloud_refresh", &chain("singleton-before-login"))
            .unwrap();
        let mut login = bound("login");
        login.bind_credential_owner().expect("bind");
        login.refresh_source_account = Some("jottacloud_refresh".to_string());
        login.begin_login_chain().expect("begin the login");
        store
            .store(login_key, &chain("imported-during-login"))
            .unwrap();
        login.refresh_token = SecretString::from("login-chain".to_string());
        login.token_endpoint = endpoint.clone();
        login.username = "jotta-user".into();
        login.persist_refresh_token();
        let login_after = stored(login_key);
        let singleton_after_login = token_of(&store.get("jottacloud_refresh").unwrap_or_default());
        let login_singleton_pending = pending_of("jottacloud_refresh").is_some();
        let mut vacant = bound("vacant");
        vacant.bind_credential_owner().expect("bind");
        vacant.begin_login_chain().expect("begin the login");
        vacant.refresh_token = SecretString::from("vacant-chain".to_string());
        vacant.token_endpoint = endpoint.clone();
        vacant.username = "jotta-user".into();
        vacant.persist_refresh_token();
        let vacant_after = token_of(&stored(vacant_key));
        drop((login, vacant));

        // The key rewritten with the same token in another form between the
        // read and the write: the same chain, written over.
        let same = "jottacloud_refresh_same";
        store.store(same, &chain("same-a")).unwrap();
        let mut rewriting = bound("same");
        assert!(runtime
            .block_on(rewriting.try_connect_with_refresh())
            .unwrap());
        let mut rewritten: serde_json::Value = serde_json::from_str(&stored(same)).unwrap();
        rewritten["note"] = "rewritten".into();
        let rewritten_token = token_of(&rewritten.to_string());
        *IMPORT_BEFORE_WRITE.lock().unwrap() =
            Some((same.to_string(), rewritten.to_string(), None));
        rewriting.token_expiry = Instant::now();
        runtime
            .block_on(rewriting.refresh_if_needed())
            .expect("refresh");
        let same_after = token_of(&stored(same));
        let same_pending = pending_of(same).is_some();
        drop(rewriting);

        // Another process deleted the key a pending rotation is filed for.
        let gone = "jottacloud_refresh_gone";
        let count = partitions::chain_deletions(&store, owner, gone)
            .expect("count")
            .generation;
        let mut kept: serde_json::Value = serde_json::from_str(&chain("pending-gone")).unwrap();
        kept[PENDING_GEN] = count.into();
        PENDING_ROTATIONS.lock().unwrap().insert(
            (owner, gone.to_string()),
            zeroize::Zeroizing::new(kept.to_string()),
        );
        let before_delete = JottacloudProvider::load_refresh_chain(Some(first), Some(owner), gone)
            .chain()
            .map(|((rt, _, _), _)| rt);
        let elsewhere =
            partitions::begin_chain_deletion(&store, owner, gone).expect("begin elsewhere");
        partitions::end_chain_deletion(&store, owner, gone, elsewhere, true)
            .expect("delete elsewhere");
        let after_delete = JottacloudProvider::load_refresh_chain(Some(first), Some(owner), gone)
            .chain()
            .map(|((rt, _, _), _)| rt);
        let gone_pending = pending_of(gone).is_some();
        // A deletion here is counted for every process.
        delete_refresh_chain::<String>(&store, Some(first), gone, || Ok(())).expect("delete");
        let counted = partitions::chain_deletions(&store, owner, gone).expect("count");

        // The legacy owner's two copies of a chain.
        let same = |a: &str, b: &str| token_of(a) == token_of(b);
        let copies = "jottacloud_refresh_copies";
        partitions::store_imported_credential_for_user(
            &store,
            first,
            copies,
            Some("jottacloud_refresh"),
            &chain("copies-a"),
        )
        .unwrap();
        let both = partitions::replace_owner_aware_if_unchanged(
            &store,
            Some(first),
            copies,
            "jottacloud_refresh",
            Some(&chain("copies-a")),
            &chain("copies-b"),
            &same,
            None,
            &[],
            false,
        )
        .expect("row write");
        let row_b = token_of(&stored(copies));
        let vault_b = token_of(&store.get(copies).unwrap_or_default());
        let vault_first = partitions::replace_owner_aware_if_unchanged(
            &store,
            Some(partitions::LEGACY_ONLY_ACCOUNT),
            copies,
            "jottacloud_refresh",
            Some(&chain("copies-b")),
            &chain("copies-c"),
            &same,
            None,
            &[],
            false,
        )
        .expect("vault write");
        let row_c = token_of(&stored(copies));
        store.store(copies, &chain("vault-own")).unwrap();
        partitions::replace_owner_aware_if_unchanged(
            &store,
            Some(first),
            copies,
            "jottacloud_refresh",
            Some(&chain("copies-c")),
            &chain("copies-d"),
            &same,
            None,
            &[],
            false,
        )
        .expect("row write");
        let row_d = token_of(&stored(copies));
        let vault_own = token_of(&store.get(copies).unwrap_or_default());

        // The two copies hold the same chain in other bytes: each follows.
        let bytes = "jottacloud_refresh_bytes";
        let reformatted = |token: &str| {
            let mut json: serde_json::Value = serde_json::from_str(&chain(token)).unwrap();
            json["note"] = "other bytes".into();
            json.to_string()
        };
        partitions::store_imported_credential_for_user(
            &store,
            first,
            bytes,
            Some("jottacloud_refresh"),
            &chain("bytes-a"),
        )
        .unwrap();
        store.store(bytes, &reformatted("bytes-a")).unwrap();
        partitions::replace_owner_aware_if_unchanged(
            &store,
            Some(first),
            bytes,
            "jottacloud_refresh",
            Some(&chain("bytes-a")),
            &chain("bytes-b"),
            &same,
            None,
            &[],
            false,
        )
        .expect("row write");
        let vault_bytes_b = token_of(&store.get(bytes).unwrap_or_default());
        partitions::store_credential_for_user(
            &store,
            first,
            bytes,
            "jottacloud_refresh",
            &reformatted("bytes-b"),
        )
        .unwrap();
        partitions::replace_owner_aware_if_unchanged(
            &store,
            Some(partitions::LEGACY_ONLY_ACCOUNT),
            bytes,
            "jottacloud_refresh",
            Some(&chain("bytes-b")),
            &chain("bytes-c"),
            &same,
            None,
            &[],
            false,
        )
        .expect("vault write");
        let row_bytes_c = token_of(&stored(bytes));

        // A rotation whose deletions cannot be checked is withheld, and the
        // key reads as nothing; once they can be, and match, it is used.
        let unread = "jottacloud_refresh_unread";
        PENDING_ROTATIONS.lock().unwrap().insert(
            (owner, unread.to_string()),
            zeroize::Zeroizing::new(stamped(&chain("pending-unread"))),
        );
        partitions::set_chain_deletions_raw(&store, owner, unread, "garbled").unwrap();
        let unread_withheld =
            JottacloudProvider::load_refresh_chain(Some(first), Some(owner), unread).chain();
        let unread_kept = pending_of(unread).is_some();
        partitions::set_chain_deletions_raw(&store, owner, unread, r#"{"generation":0}"#).unwrap();
        let unread_loaded =
            JottacloudProvider::load_refresh_chain(Some(first), Some(owner), unread)
                .chain()
                .map(|((rt, _, _), _)| rt);
        // One filed without its connection's count could never be checked:
        // none is filed so any more, and one is dropped, never handed out.
        let genless = "jottacloud_refresh_genless";
        PENDING_ROTATIONS.lock().unwrap().insert(
            (owner, genless.to_string()),
            zeroize::Zeroizing::new(chain("pending-genless")),
        );
        let genless_withheld =
            JottacloudProvider::load_refresh_chain(Some(first), Some(owner), genless).chain();
        let genless_kept = pending_of(genless).is_some();
        // One whose deletion is in progress is withheld, not dropped.
        let busy_delete = "jottacloud_refresh_busydelete";
        PENDING_ROTATIONS.lock().unwrap().insert(
            (owner, busy_delete.to_string()),
            zeroize::Zeroizing::new(stamped(&chain("pending-busydelete"))),
        );
        let running = partitions::begin_chain_deletion(&store, owner, busy_delete).unwrap();
        let in_progress_withheld =
            JottacloudProvider::load_refresh_chain(Some(first), Some(owner), busy_delete).chain();
        let in_progress_kept = pending_of(busy_delete).is_some();
        partitions::end_chain_deletion(&store, owner, busy_delete, running, false).unwrap();

        // A delete that fails leaves the count settled and the rotation usable.
        let failing = "jottacloud_refresh_failing";
        PENDING_ROTATIONS.lock().unwrap().insert(
            (owner, failing.to_string()),
            zeroize::Zeroizing::new(stamped(&chain("pending-failing"))),
        );
        let failed = delete_refresh_chain::<String>(&store, Some(first), failing, || {
            Err("refused".to_string())
        });
        let failed_count = partitions::chain_deletions(&store, owner, failing).expect("count");
        let failed_loaded =
            JottacloudProvider::load_refresh_chain(Some(first), Some(owner), failing)
                .chain()
                .map(|((rt, _, _), _)| rt);

        // The key is rewritten with the same token before every attempt:
        // not written, and the successor is kept.
        let busy = "jottacloud_refresh_busy";
        store.store(busy, &chain("busy-a")).unwrap();
        let mut contended = bound("busy");
        assert!(runtime
            .block_on(contended.try_connect_with_refresh())
            .unwrap());
        let busy_before = token_of(&stored(busy));
        *REWRITE_EACH_ATTEMPT.lock().unwrap() = Some(busy.to_string());
        contended.token_expiry = Instant::now();
        runtime
            .block_on(contended.refresh_if_needed())
            .expect("refresh");
        *REWRITE_EACH_ATTEMPT.lock().unwrap() = None;
        let busy_after = token_of(&stored(busy));
        let busy_pending = pending_of(busy).map(|json| token_of(&json));
        drop(contended);

        // Another process deletes the key the chain was loaded from while
        // it is exchanged: neither key gets the successor.
        let elsewhere_own = "jottacloud_refresh_elsewhere";
        store
            .store("jottacloud_refresh", &chain("singleton-elsewhere"))
            .unwrap();
        let mut loaded_from_singleton = bound("elsewhere");
        assert!(runtime
            .block_on(loaded_from_singleton.try_connect_with_refresh())
            .unwrap());
        let own_before = token_of(&stored(elsewhere_own));
        let number = partitions::begin_chain_deletion(&store, owner, "jottacloud_refresh").unwrap();
        store.delete("jottacloud_refresh").unwrap();
        partitions::end_chain_deletion(&store, owner, "jottacloud_refresh", number, true).unwrap();
        loaded_from_singleton.token_expiry = Instant::now();
        runtime
            .block_on(loaded_from_singleton.refresh_if_needed())
            .expect("refresh");
        let own_after = token_of(&stored(elsewhere_own));
        let singleton_after = store.get("jottacloud_refresh").unwrap_or_default();
        let elsewhere_pending =
            pending_of(elsewhere_own).is_some() || pending_of("jottacloud_refresh").is_some();
        drop(loaded_from_singleton);

        // Another process deletes a key the chain is written to, not the one
        // it was loaded from: that key is neither written nor kept, the
        // source still gets the successor.
        let deleted_destination = "jottacloud_refresh_destination";
        store
            .store("jottacloud_refresh", &chain("singleton-destination"))
            .unwrap();
        let mut writes_to_deleted = bound("destination");
        assert!(runtime
            .block_on(writes_to_deleted.try_connect_with_refresh())
            .unwrap());
        let destination_before = stored(deleted_destination);
        // The real delete, then this process forgets it: another process
        // shares only the count.
        partitions::delete_credential_for_user_dual(&store, first, deleted_destination).unwrap();
        DELETED_CHAINS
            .lock()
            .unwrap()
            .at
            .remove(&(owner, deleted_destination.to_string()));
        let source_before = token_of(&store.get("jottacloud_refresh").unwrap_or_default());
        writes_to_deleted.token_expiry = Instant::now();
        runtime
            .block_on(writes_to_deleted.refresh_if_needed())
            .expect("refresh");
        let destination_after = stored(deleted_destination);
        let destination_pending = pending_of(deleted_destination).is_some();
        let source_after = token_of(&store.get("jottacloud_refresh").unwrap_or_default());
        let destination_successor = writes_to_deleted.refresh_token.expose_secret().to_string();
        drop(writes_to_deleted);

        // A delete through a store handle kept after the process cache is
        // cleared is counted too.
        let kept_handle = "jottacloud_refresh_handle";
        CredentialStore::clear_cache();
        let handle_deleted =
            delete_refresh_chain::<String>(&store, Some(first), kept_handle, || Ok(()));
        let handle_count = partitions::chain_deletions(&store, owner, kept_handle).expect("count");

        server.abort();
        drop(runtime);
        PENDING_ROTATIONS.lock().unwrap().clear();
        CredentialStore::clear_cache();
        let first_filed = first_filed.expect("a refused write files the rotation");
        assert!(first_filed.starts_with("rotated-"), "{first_filed}");
        assert!(
            filed_count.is_some(),
            "the filing carries the deletion count"
        );
        let second_filed = second_filed.expect("still filed");
        assert!(second_filed.starts_with("rotated-") && second_filed != first_filed);
        assert!(other_kept, "another connection's rotation stays");
        assert_eq!(token_of(&nobase_after), "imported-nobase");
        assert!(
            singleton_written.starts_with("rotated-"),
            "{singleton_written}"
        );
        assert!(nobase_pending, "the unwritten rotation is kept");
        assert_eq!(nobase_loaded.as_deref(), Some("imported-nobase"));
        assert_eq!(token_of(&login_after), "imported-during-login");
        assert_eq!(singleton_after_login, "singleton-before-login");
        assert!(!login_singleton_pending, "a login writes only its own keys");

        assert_eq!(vacant_after, "vacant-chain");
        assert!(rewritten_token.starts_with("rotated-"));
        assert!(
            same_after.starts_with("rotated-") && same_after != rewritten_token,
            "{same_after}"
        );
        assert!(!same_pending, "written, nothing filed");
        assert_eq!(before_delete.as_deref(), Some("pending-gone"));
        assert_eq!(after_delete, None);
        assert!(!gone_pending, "the rotation is dropped");
        assert_eq!(
            counted,
            partitions::ChainDeletions {
                generation: count + 2,
                in_progress: 0
            }
        );
        assert!(both && vault_first);
        assert_eq!((row_b.as_str(), vault_b.as_str()), ("copies-b", "copies-b"));
        assert_eq!(row_c, "copies-c");
        assert_eq!(
            (row_d.as_str(), vault_own.as_str()),
            ("copies-d", "vault-own")
        );
        assert_eq!(
            vault_bytes_b, "bytes-b",
            "the vault copy in other bytes follows"
        );
        assert_eq!(row_bytes_c, "bytes-c", "the row in other bytes follows");
        assert!(unread_withheld.is_none() && unread_kept);
        assert_eq!(unread_loaded.as_deref(), Some("pending-unread"));
        assert!(genless_withheld.is_none() && !genless_kept);
        assert!(in_progress_withheld.is_none() && in_progress_kept);
        assert!(failed.is_err());
        assert!(failed_count.settled(), "{failed_count:?}");
        assert_eq!(failed_loaded.as_deref(), Some("pending-failing"));
        assert_eq!(busy_after, busy_before, "the key is not written");
        let busy_pending = busy_pending.expect("the successor is kept");
        assert!(busy_pending.starts_with("rotated-") && busy_pending != busy_before);
        assert_eq!(own_after, own_before, "{own_after}");
        assert_eq!(singleton_after, "", "the deleted key stays deleted");
        assert!(!elsewhere_pending, "nothing is kept for either key");
        assert!(
            destination_before.contains("rotated-"),
            "the connect wrote the destination: {destination_before}"
        );
        assert_eq!(destination_after, "", "the deleted key stays deleted");
        assert!(!destination_pending, "nothing is kept for the deleted key");
        // The source gets this exchange's successor, not only an earlier one.
        assert_eq!(source_after, destination_successor, "{source_before}");
        assert_ne!(source_after, source_before);
        assert!(handle_deleted.is_ok());
        assert_eq!(
            handle_count,
            partitions::ChainDeletions {
                generation: 1,
                in_progress: 0
            }
        );
    }

    /// A login that begins with no vault open initializes it before its
    /// exchange, as the rotation would, so the keys are read first and the
    /// login's chain is persisted.
    #[test]
    fn a_login_with_no_vault_open_persists_its_chain() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_login_with_no_vault_open_persists_its_chain",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        // Before the first initialization: the vault is created in master
        // mode, and no keyring slot is touched.
        std::env::set_var("AEROFTP_MASTER_PASSWORD", "jotta-login-init-pass");
        CredentialStore::clear_cache();
        assert!(CredentialStore::from_cache().is_none(), "no vault open");
        let mut login = JottacloudProvider::new(JottacloudConfig {
            login_token: SecretString::from(String::new()),
            device: "Jotta".into(),
            mountpoint: "Archive".into(),
            initial_path: None,
        })
        .with_profile_id("fresh");
        login.bind_credential_owner().expect("bind");
        login.begin_login_chain().expect("begin the login");
        login.refresh_token = SecretString::from("login-chain".to_string());
        login.token_endpoint = "http://127.0.0.1:9/token".into();
        login.username = "jotta-user".into();
        login.persist_refresh_token();
        let store = CredentialStore::from_cache().expect("the vault is open now");
        let persisted = stored_refresh_token(store.get("jottacloud_refresh_fresh").ok().as_deref());
        let pending = PENDING_ROTATIONS.lock().unwrap().is_empty();
        std::env::remove_var("AEROFTP_MASTER_PASSWORD");
        CredentialStore::clear_cache();
        assert_eq!(persisted, "login-chain");
        assert!(pending, "written, nothing kept pending");
    }

    /// A sign-in over a row its reader withholds (an unstamped copy of the
    /// vault's chain on an account not aligned yet, while profile tags are
    /// pending) writes its own chain there, stamped: the compare-and-swap
    /// compares with the row as the sign-in read it, which was no row.
    #[test]
    fn a_login_over_a_withheld_row_stores_its_chain() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_login_over_a_withheld_row_stores_its_chain",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-withheld-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-withheld-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root = store.derive_user_partition_wrapping_key();
        let other = partitions::create_passphrase_less_user(&mut conn, &root, "Other", None, None)
            .expect("other")
            .id;
        let locked = partitions::create_user(&mut conn, &root, "Locked", None, None, Some("pass"))
            .expect("locked")
            .id;
        partitions::clear_user_session();
        let key = "jottacloud_refresh_w";
        let owners = serde_json::json!({
            "refresh_token": "owners-chain", "token_endpoint": "http://127.0.0.1:9/token",
            "username": "jotta-user",
        })
        .to_string();
        store.store(key, &owners).expect("the owner's chain");
        partitions::set_user_credential_for(
            &conn,
            &root,
            other,
            key,
            "jottacloud_refresh",
            &owners,
        )
        .expect("the copy");
        // The locked account's tags wait for its unlock.
        conn.execute(
            "INSERT INTO global_state(key, value, updated_at) VALUES (?1, '1', 0)",
            rusqlite::params![format!("profile_tags_pending_{locked}")],
        )
        .expect("pending tags");
        partitions::set_active_user(&conn, other).expect("switch");
        let withheld =
            partitions::resolve_credential_for_user_owner_aware(&store, other, key).expect("read");

        let mut login = JottacloudProvider::new(JottacloudConfig {
            login_token: SecretString::from(String::new()),
            device: "Jotta".into(),
            mountpoint: "Archive".into(),
            initial_path: None,
        })
        .with_profile_id("w");
        login.bind_credential_owner().expect("bind");
        login.begin_login_chain().expect("begin the login");
        login.refresh_token = SecretString::from("login-chain".to_string());
        login.token_endpoint = "http://127.0.0.1:9/token".into();
        login.username = "jotta-user".into();
        login.persist_refresh_token();
        let row = partitions::resolve_credential_for_user_owner_aware(&store, other, key)
            .expect("read the sign-in");
        let persisted = stored_refresh_token(row.as_deref().map(|r| r.as_str()));
        let pending = PENDING_ROTATIONS.lock().unwrap().is_empty();
        let vault = stored_refresh_token(store.get(key).ok().as_deref());
        CredentialStore::clear_cache();
        assert!(
            withheld.is_none(),
            "the copy is withheld before the sign-in"
        );
        assert_eq!(persisted, "login-chain");
        assert!(pending, "written, nothing kept pending");
        assert_eq!(vault, "owners-chain", "the owner's vault copy stays");
    }

    /// A refresh whose key turns withheld between its read and its write (a
    /// keystore restore meanwhile: profile tags pending for a locked
    /// account, the bound account's alignment to run again) does not write
    /// the key, and does not take it as replaced by a chain
    /// written since: the rotation stays pending, as for a key withheld when
    /// the refresh reads it.
    #[test]
    fn a_refresh_whose_key_turns_withheld_keeps_its_rotation_pending() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_refresh_whose_key_turns_withheld_keeps_its_rotation_pending",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-turns-withheld-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-turns-withheld-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root = store.derive_user_partition_wrapping_key();
        let other = partitions::create_passphrase_less_user(&mut conn, &root, "Other", None, None)
            .expect("other")
            .id;
        let locked = partitions::create_user(&mut conn, &root, "Locked", None, None, Some("pass"))
            .expect("locked")
            .id;
        partitions::clear_user_session();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let calls = Arc::new(Mutex::new(0usize));
        let (endpoint, server) = runtime.block_on(async {
            let calls = calls.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |_body: String| {
                    let calls = calls.clone();
                    async move {
                        let call = {
                            let mut calls = calls.lock().unwrap();
                            *calls += 1;
                            *calls
                        };
                        axum::Json(serde_json::json!({
                            "access_token": format!("access-{call}"),
                            "refresh_token": format!("rotated-{call}"),
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let key = "jottacloud_refresh_w";
        let owners = serde_json::json!({
            "refresh_token": "owners-chain", "token_endpoint": endpoint, "username": "jotta-user",
        })
        .to_string();
        store.store(key, &owners).expect("the owner's chain");
        partitions::set_user_credential_for(
            &conn,
            &root,
            other,
            key,
            "jottacloud_refresh",
            &owners,
        )
        .expect("the copy");
        partitions::set_active_user(&conn, other).expect("switch");
        let row = || {
            partitions::get_user_credential_for(
                &partitions::open_or_init_cli().unwrap(),
                &root,
                other,
                key,
            )
            .unwrap()
            .map(|value| value.to_string())
        };
        let pending = || {
            PENDING_ROTATIONS
                .lock()
                .unwrap()
                .iter()
                .find(|((_, account), _)| account == key)
                .map(|(_, json)| stored_refresh_token(Some(json.as_str())))
        };
        let mut provider = JottacloudProvider::new(JottacloudConfig {
            login_token: SecretString::from(String::new()),
            device: "Jotta".into(),
            mountpoint: "Archive".into(),
            initial_path: None,
        })
        .with_profile_id("w");
        provider.set_credential_user(Some(other));
        assert!(runtime
            .block_on(provider.try_connect_with_refresh())
            .unwrap());
        let connected = row();
        let connected_pending = pending();

        *RESTORED_BEFORE_ATTEMPT.lock().unwrap() = Some((key.to_string(), locked, other));
        provider.token_expiry = Instant::now();
        runtime
            .block_on(provider.refresh_if_needed())
            .expect("refresh");
        *RESTORED_BEFORE_ATTEMPT.lock().unwrap() = None;
        let refreshed = row();
        let kept = pending();
        let withheld = matches!(
            partitions::read_checked_row(
                &partitions::open_or_init_cli().unwrap(),
                &store,
                &root,
                other,
                key,
            )
            .expect("read"),
            partitions::CheckedRow::Withheld
        );
        drop(provider);
        server.abort();
        CredentialStore::clear_cache();
        assert_eq!(
            stored_refresh_token(connected.as_deref()),
            "rotated-1",
            "the connection wrote its rotation while the row was readable"
        );
        assert_eq!(
            connected_pending, None,
            "nothing pending after the connection"
        );
        assert!(withheld, "the row is withheld after the refresh");
        assert_eq!(refreshed, connected, "the withheld row is not written");
        assert_eq!(
            kept.as_deref(),
            Some("rotated-2"),
            "the rotation stays pending, not taken as replaced"
        );
    }

    /// A chain imported while a rotation is pending wins: the next connection
    /// sends the imported chain and drops the rotation, and a connection that
    /// began before a later import does not write its rotation over it.
    #[test]
    fn an_imported_chain_wins_over_a_pending_or_live_rotation() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::an_imported_chain_wins_over_a_pending_or_live_rotation",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-import-test-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-import-test-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let (endpoint, server) = runtime.block_on(async {
            let sent = sent.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |body: String| {
                    let sent = sent.clone();
                    async move {
                        let call = {
                            let mut sent = sent.lock().unwrap();
                            sent.push(body);
                            sent.len()
                        };
                        axum::Json(serde_json::json!({
                            "access_token": format!("access-{call}"),
                            "refresh_token": format!("rotated-{call}"),
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let chain = |token: &str| {
            serde_json::json!({
                "refresh_token": token, "token_endpoint": endpoint, "username": "jotta-user",
            })
            .to_string()
        };
        let key = "jottacloud_refresh_imported".to_string();
        let import = |token: &str| {
            partitions::store_imported_credential_for_user(
                &store,
                first,
                &key,
                Some("jottacloud_refresh"),
                &chain(token),
            )
            .expect("import a chain")
        };
        let stored = || {
            partitions::resolve_credential_for_user(&store, first, &key)
                .unwrap()
                .map(|value| value.to_string())
                .unwrap_or_default()
        };
        // A rotation is pending over the stored chain when a chain is imported.
        import("stored-chain");
        let mut pending: serde_json::Value =
            serde_json::from_str(&chain("pending-rotation")).unwrap();
        pending[PENDING_BASE] = "stored-chain".into();
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, key.clone()),
            zeroize::Zeroizing::new(stamped(&pending.to_string())),
        );
        import("imported-chain");
        let bound = || {
            let mut provider = JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id("imported");
            provider.set_credential_user(Some(first));
            provider
        };
        let mut live = bound();
        assert!(runtime.block_on(live.try_connect_with_refresh()).unwrap());
        let first_sent = sent.lock().unwrap()[0].clone();
        let dropped = !PENDING_ROTATIONS
            .lock()
            .unwrap()
            .contains_key(&(None, key.clone()));
        let after_connect = stored();
        // A refresh with nothing written meanwhile stores its rotation.
        live.token_expiry = Instant::now();
        runtime
            .block_on(live.refresh_if_needed())
            .expect("the first refresh succeeds");
        let after_plain_refresh = stored();

        // Another import while that connection is live: its next refresh
        // keeps its own chain in memory and leaves the imported one stored.
        import("imported-again");
        live.token_expiry = Instant::now();
        runtime
            .block_on(live.refresh_if_needed())
            .expect("the refresh succeeds");
        let after_refresh = stored();
        // and so does every later one of that connection.
        live.token_expiry = Instant::now();
        runtime
            .block_on(live.refresh_if_needed())
            .expect("the second refresh succeeds");
        let after_second_refresh = stored();
        let refreshed_pending = PENDING_ROTATIONS
            .lock()
            .unwrap()
            .contains_key(&(None, key.clone()));
        drop(live);
        let mut next = bound();
        assert!(runtime.block_on(next.try_connect_with_refresh()).unwrap());
        let sent = sent.lock().unwrap().clone();

        server.abort();
        drop(runtime);
        PENDING_ROTATIONS
            .lock()
            .unwrap()
            .retain(|(_, account), _| account != &key);
        CredentialStore::clear_cache();
        assert!(
            first_sent.contains("refresh_token=imported-chain"),
            "{first_sent}"
        );
        assert!(dropped, "the pending rotation is dropped");
        assert!(after_connect.contains("rotated-1"), "{after_connect}");
        assert!(
            after_plain_refresh.contains("rotated-2"),
            "{after_plain_refresh}"
        );
        assert_eq!(sent.len(), 5, "{sent:?}");
        assert!(sent[1].contains("refresh_token=rotated-1"), "{}", sent[1]);
        assert!(sent[2].contains("refresh_token=rotated-2"), "{}", sent[2]);
        assert!(sent[3].contains("refresh_token=rotated-3"), "{}", sent[3]);
        assert!(
            after_refresh.contains("imported-again"),
            "the live rotation did not overwrite the import: {after_refresh}"
        );
        assert!(
            after_second_refresh.contains("imported-again"),
            "a later rotation did not overwrite the import: {after_second_refresh}"
        );
        assert!(!refreshed_pending, "nothing pending over the import");
        assert!(
            sent[4].contains("refresh_token=imported-again"),
            "{}",
            sent[4]
        );
    }

    /// The account a delete names owns it, whatever the key: a Jottacloud
    /// chain is not prefix-classified, so deleting the first account's chain
    /// while the second was active dropped the second's kept rotation and
    /// left the first's. A delete naming no account (`purge_profile_secrets`
    /// read none) is no account's: it once read the account activated since,
    /// and took the second's partition copy and rotation with the vault's.
    #[test]
    fn a_delete_drops_the_rotation_of_the_account_it_names() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_delete_drops_the_rotation_of_the_account_it_names",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-named-delete-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-named-delete-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account")
            .id;
        partitions::set_active_user(&conn, second).expect("activate the second account");
        let key = "jottacloud_refresh_named".to_string();
        // The first account owns the shared vault: its rotations are filed
        // under no account, the second's under its own.
        for owner in [None, Some(second)] {
            PENDING_ROTATIONS.lock().unwrap().insert(
                (owner, key.clone()),
                zeroize::Zeroizing::new(format!("pending-{owner:?}")),
            );
        }
        let kept = |owner: Option<i64>| {
            PENDING_ROTATIONS
                .lock()
                .unwrap()
                .contains_key(&(owner, key.clone()))
        };
        partitions::delete_credential_dual_as(&store, Some(first), &key).unwrap();
        let named = (kept(None), kept(Some(second)));
        partitions::store_credential_for_user(&store, second, &key, "jottacloud_refresh", "chain")
            .expect("store the second's chain");
        store.store(&key, "chain").expect("store the vault copy");
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, key.clone()),
            zeroize::Zeroizing::new("pending-none".to_string()),
        );
        partitions::delete_credential_dual_as(&store, None, &key).unwrap();
        let ownerless = (
            store.get(&key).is_ok(),
            partitions::resolve_credential_for_user(&store, second, &key)
                .expect("read")
                .is_some(),
            kept(Some(second)),
            PENDING_ROTATIONS
                .lock()
                .unwrap()
                .contains_key(&(None, key.clone())),
        );
        PENDING_ROTATIONS
            .lock()
            .unwrap()
            .retain(|(_, account), _| account != &key);
        CredentialStore::clear_cache();
        assert_eq!(
            named,
            (false, true),
            "the named account's rotation goes, the active one's stays"
        );
        assert_eq!(
            ownerless,
            (false, true, true, false),
            "(vault, second's partition copy, second's rotation, no account's rotation) \
             after a delete naming no account"
        );
    }

    /// A partition that refused to delete a refresh chain was ignored: the
    /// delete answered Ok and was recorded, and the copy left there is read
    /// ahead of the vault. The delete fails now, for both entrypoints, and
    /// records nothing.
    #[test]
    fn a_refresh_chain_the_partition_keeps_fails_its_delete() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_refresh_chain_the_partition_keeps_fails_its_delete",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-kept-copy-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-kept-copy-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let key = "jottacloud_refresh_kept".to_string();
        partitions::store_credential_for_user(&store, first, &key, "jottacloud_refresh", "chain")
            .expect("store the chain");
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, key.clone()),
            zeroize::Zeroizing::new("pending".to_string()),
        );
        partitions::PARTITION_DELETE_REFUSED.with(|refused| refused.set(true));
        let mut wrong = Vec::new();
        for entrypoint in ["for user", "as"] {
            store.store(&key, "chain").expect("store the vault copy");
            let deleted = match entrypoint {
                "for user" => partitions::delete_credential_for_user_dual(&store, first, &key),
                _ => partitions::delete_credential_dual_as(&store, Some(first), &key),
            };
            let recorded = DELETED_CHAINS
                .lock()
                .unwrap()
                .at
                .contains_key(&(None, key.clone()));
            let kept = PENDING_ROTATIONS
                .lock()
                .unwrap()
                .contains_key(&(None, key.clone()));
            if deleted.is_ok() || recorded || !kept {
                wrong.push(format!(
                    "{entrypoint}: {deleted:?}, recorded {recorded}, rotation kept {kept}"
                ));
            }
        }
        partitions::PARTITION_DELETE_REFUSED.with(|refused| refused.set(false));
        let partition = partitions::resolve_credential_for_user(&store, first, &key)
            .expect("read")
            .is_some();
        PENDING_ROTATIONS
            .lock()
            .unwrap()
            .retain(|(_, account), _| account != &key);
        CredentialStore::clear_cache();
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert!(partition, "the refused copy is still there");
    }

    /// A failed account lookup was read as no account: a delete removed the
    /// vault copy and kept the partition's, which readers prefer, and an
    /// unbound provider filed its unstored rotation under the legacy stores'
    /// owner. Both delete entry points refuse now before either copy
    /// changes, and the rotation is filed under no owner.
    #[test]
    fn a_failed_account_lookup_deletes_nothing_and_files_no_rotation() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_failed_account_lookup_deletes_nothing_and_files_no_rotation",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-lookup-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-lookup-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let key = "jottacloud_refresh_lookup".to_string();
        partitions::store_credential_for_user(&store, first, &key, "jottacloud_refresh", "chain")
            .expect("store the chain");
        store.store(&key, "chain").expect("store the vault copy");
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, key.clone()),
            zeroize::Zeroizing::new("pending".to_string()),
        );
        partitions::ACCOUNT_LOOKUP_FAILS.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut wrong = Vec::new();
        for entrypoint in ["active", "gui"] {
            let deleted = match entrypoint {
                "active" => partitions::delete_active_credential_dual(&store, &key),
                _ => {
                    // The gui entry point passes the account it just checked,
                    // read the way the real command reads it; a lookup that
                    // fails fails the delete, never a vault-only one.
                    match partitions::active_user_id_for_write() {
                        Ok(gui_user) => tauri::async_runtime::block_on(
                            crate::delete_credential_for_active_account(
                                CredentialStore::from_cache().expect("cached vault"),
                                key.clone(),
                                gui_user,
                            ),
                        ),
                        Err(e) => Err(e),
                    }
                }
            };
            let vault = store.get(&key).is_ok();
            let recorded = DELETED_CHAINS
                .lock()
                .unwrap()
                .at
                .keys()
                .any(|(_, account)| account == &key);
            let kept = PENDING_ROTATIONS
                .lock()
                .unwrap()
                .contains_key(&(None, key.clone()));
            if deleted.is_ok() || !vault || recorded || !kept {
                wrong.push(format!(
                    "{entrypoint}: {deleted:?}, vault kept {vault}, recorded {recorded}, rotation kept {kept}"
                ));
            }
        }
        // An unbound provider whose rotated chain finds no account to go to.
        let mut provider = JottacloudProvider::new(JottacloudConfig {
            login_token: SecretString::from(String::new()),
            device: "Jotta".into(),
            mountpoint: "Archive".into(),
            initial_path: None,
        })
        .with_profile_id("unbound-lookup");
        provider.refresh_token = SecretString::from("successor".to_string());
        provider.persist_refresh_token();
        partitions::ACCOUNT_LOOKUP_FAILS.store(false, std::sync::atomic::Ordering::SeqCst);
        let unbound = "jottacloud_refresh_unbound-lookup";
        let filed: Vec<_> = PENDING_ROTATIONS
            .lock()
            .unwrap()
            .keys()
            .filter(|(_, account)| account == unbound)
            .map(|(owner, _)| *owner)
            .collect();
        let stored = store.get(unbound).is_ok();
        let partition = partitions::resolve_credential_for_user(&store, first, &key)
            .expect("read")
            .is_some();
        PENDING_ROTATIONS
            .lock()
            .unwrap()
            .retain(|(_, account), _| account != &key && account != unbound);
        CredentialStore::clear_cache();
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert!(partition, "the partition copy is still there");
        assert!(filed.is_empty(), "rotation filed under {filed:?}");
        assert!(!stored, "the successor reached the vault");
    }

    /// An account store that is there but cannot be read is not "no account":
    /// taken for one, a delete removed the vault copy and kept the partition
    /// copy readers prefer. An active value that is not an id, no active
    /// account while accounts exist, and a file that is not a database are
    /// errors for both delete entry points, and both copies stay. The same
    /// delete on the restored store goes through (the control).
    #[test]
    fn an_account_store_that_cannot_be_read_deletes_neither_copy() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::an_account_store_that_cannot_be_read_deletes_neither_copy",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-corrupt-store-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-corrupt-store-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let first = partitions::get_active_user(&partitions::open_or_init_cli().expect("DB"))
            .expect("active user")
            .expect("first account")
            .id;
        let database = partitions::cli_db_path().expect("partition DB path");
        let key = "jottacloud_refresh_corrupt";
        let delete = |entrypoint: &str| match entrypoint {
            "active" => partitions::delete_active_credential_dual(&store, key),
            _ => {
                // The gui entry point passes the account it just checked,
                // read the way the real command reads it; a lookup that fails
                // fails the delete, never a vault-only one.
                match partitions::active_user_id_for_write() {
                    Ok(gui_user) => {
                        tauri::async_runtime::block_on(crate::delete_credential_for_active_account(
                            CredentialStore::from_cache().expect("cached vault"),
                            key.to_string(),
                            gui_user,
                        ))
                    }
                    Err(e) => Err(e),
                }
            }
        };
        let mut wrong = Vec::new();
        for case in ["not an id", "no active account", "not a database"] {
            for entrypoint in ["active", "gui"] {
                partitions::store_credential_for_user(
                    &store,
                    first,
                    key,
                    "jottacloud_refresh",
                    "chain",
                )
                .expect("store the partition copy");
                store.store(key, "chain").expect("store the vault copy");
                let conn = partitions::open_or_init_cli().expect("DB");
                conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                    .expect("checkpoint");
                let saved = std::fs::read(&database).expect("back up the DB");
                match case {
                    "not an id" => {
                        conn.execute(
                            "UPDATE global_state SET value = 'garbage' WHERE key = 'active_user_id'",
                            [],
                        )
                        .expect("corrupt the active value");
                        drop(conn);
                    }
                    "no active account" => {
                        conn.execute("DELETE FROM global_state WHERE key = 'active_user_id'", [])
                            .expect("drop the active value");
                        drop(conn);
                    }
                    _ => {
                        drop(conn);
                        for suffix in ["-wal", "-shm"] {
                            let mut side = database.clone().into_os_string();
                            side.push(suffix);
                            let _ = std::fs::remove_file(side);
                        }
                        std::fs::write(&database, vec![0x5a; 8192]).expect("overwrite the DB");
                    }
                }
                let deleted = delete(entrypoint);
                std::fs::write(&database, &saved).expect("restore the DB");
                for suffix in ["-wal", "-shm"] {
                    let mut side = database.clone().into_os_string();
                    side.push(suffix);
                    let _ = std::fs::remove_file(side);
                }
                let vault = store.get(key).is_ok();
                let partition = partitions::resolve_credential_for_user(&store, first, key)
                    .expect("read the restored store")
                    .is_some();
                if deleted.is_ok() || !vault || !partition {
                    wrong.push(format!(
                        "{case} ({entrypoint}): {deleted:?}, vault kept {vault}, partition kept {partition}"
                    ));
                }
                let control = delete(entrypoint);
                let vault = store.get(key).is_ok();
                let partition = partitions::resolve_credential_for_user(&store, first, key)
                    .expect("read")
                    .is_some();
                if control.is_err() || vault || partition {
                    wrong.push(format!(
                        "control after {case} ({entrypoint}): {control:?}, vault {vault}, partition {partition}"
                    ));
                }
            }
        }
        CredentialStore::clear_cache();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A delete removed the vault copy, recorded itself, and only then the
    /// partition copy: a connection that began in between took the new clock,
    /// read the partition copy, and stored its rotated chain again. Both
    /// copies go before a connection can begin now. The connection starts
    /// inside the partition step and is given time to finish there.
    #[test]
    fn a_connection_begun_during_a_delete_reads_no_copy_left() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_connection_begun_during_a_delete_reads_no_copy_left",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-midway-delete-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-midway-delete-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let (endpoint, server) = runtime.block_on(async {
            let sent = sent.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |body: String| {
                    let sent = sent.clone();
                    async move {
                        sent.lock().unwrap().push(body);
                        axum::Json(serde_json::json!({
                            "access_token": "access", "refresh_token": "rotated",
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let key = "jottacloud_refresh_midway";
        let chain = serde_json::json!({
            "refresh_token": "stored", "token_endpoint": endpoint, "username": "jotta-user",
        })
        .to_string();
        partitions::store_credential_for_user(&store, first, key, "jottacloud_refresh", &chain)
            .expect("store the chain");
        store.store(key, &chain).expect("store the vault copy");
        // Built first: building reads the deletion clock, which the partition
        // step below runs under.
        let mut provider = JottacloudProvider::new(JottacloudConfig {
            login_token: SecretString::from(String::new()),
            device: "Jotta".into(),
            mountpoint: "Archive".into(),
            initial_path: None,
        })
        .with_profile_id("midway");
        provider.set_credential_user(Some(first));
        let mut connection = None;
        partitions::delete_credential_dual_with(
            &store,
            key,
            || Some(first),
            |user| {
                let started = runtime.spawn(async move {
                    let connected = provider.try_connect_with_refresh().await;
                    (provider, connected)
                });
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
                while !started.is_finished() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                connection = Some(started);
                partitions::unmirror_credential_for_user_best_effort_any(user, key);
                Ok(())
            },
        )
        .unwrap();
        let (_provider, connected) = runtime
            .block_on(connection.expect("the partition step ran"))
            .unwrap();
        let refreshed = std::mem::take(&mut *sent.lock().unwrap());
        let vault = store.get(key).ok().map(|value| value.to_string());
        let partition = partitions::resolve_credential_for_user(&store, first, key)
            .expect("read")
            .map(|value| value.to_string());
        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
        assert_eq!(
            (connected.ok(), refreshed, vault, partition),
            (Some(false), Vec::<String>::new(), None, None),
            "the connection found a copy the delete had not removed yet"
        );
    }

    /// An exchange already waiting on Jotta when its profile is deleted must
    /// not store the chain it gets back: the delete removed the stored copies,
    /// and writing the rotated chain restored the authorization it took away.
    /// A chain the profile loaded from the shared singleton is written to the
    /// profile's own key too: deleting the singleton must keep it from both.
    #[test]
    fn a_refresh_answered_after_its_chain_was_deleted_stores_nothing() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::Arc;
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_refresh_answered_after_its_chain_was_deleted_stores_nothing",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-held-refresh-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-held-refresh-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // The endpoint says the exchange arrived, then answers only once the
        // test has deleted the chain.
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(tokio::sync::Mutex::new(
            None::<tokio::sync::oneshot::Receiver<()>>,
        ));
        let (endpoint, server) = runtime.block_on(async {
            let held = held.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |_body: String| {
                    let arrived_tx = arrived_tx.clone();
                    let held = held.clone();
                    async move {
                        arrived_tx.send(()).unwrap();
                        if let Some(deleted) = held.lock().await.take() {
                            let _ = deleted.await;
                        }
                        axum::Json(serde_json::json!({
                            "access_token": "access", "refresh_token": "rotated",
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let chain = serde_json::json!({
            "refresh_token": "stored", "token_endpoint": endpoint, "username": "jotta-user",
        })
        .to_string();
        // (profile, the key its chain is loaded from and deleted under, the
        // account the provider is bound to, the account the delete names).
        // The explicit legacy scope reads the vault, which a delete naming no
        // account and one naming the legacy owner (the first account) both
        // remove: one storage, so either delete stops its rotation.
        let legacy = partitions::LEGACY_ONLY_ACCOUNT;
        assert_eq!(
            partitions::credential_owner_and_fallback(Some(first)).expect("legacy owner"),
            (Some(first), true),
            "the first account owns the shared vault"
        );
        let mut wrong = Vec::new();
        for (profile, loaded, bound, deleter) in [
            ("held", "jottacloud_refresh_held", first, Some(first)),
            ("from-singleton", "jottacloud_refresh", first, Some(first)),
            (
                "legacy-scope",
                "jottacloud_refresh_legacy-scope",
                legacy,
                None,
            ),
            (
                "legacy-owner-delete",
                "jottacloud_refresh_legacy-owner-delete",
                legacy,
                Some(first),
            ),
        ] {
            if bound != legacy {
                partitions::store_credential_for_user(
                    &store,
                    first,
                    loaded,
                    "jottacloud_refresh",
                    &chain,
                )
                .expect("store the chain");
            }
            store.store(loaded, &chain).expect("store the vault copy");
            let (deleted_tx, deleted_rx) = tokio::sync::oneshot::channel::<()>();
            *runtime.block_on(held.lock()) = Some(deleted_rx);
            let mut provider = JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id(profile);
            provider.set_credential_user(Some(bound));
            let exchange = runtime.spawn(async move {
                let connected = provider.try_connect_with_refresh().await;
                (provider, connected)
            });
            arrived_rx
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("the exchange reached the endpoint");
            match deleter {
                None => partitions::delete_credential_dual_as(&store, None, loaded).unwrap(),
                Some(user) => {
                    partitions::delete_credential_for_user_dual(&store, user, loaded).unwrap()
                }
            }
            deleted_tx.send(()).unwrap();
            let (_provider, connected) = runtime.block_on(exchange).unwrap();
            if !matches!(connected, Ok(true)) {
                wrong.push(format!("{profile}: {connected:?}"));
            }
            for key in [format!("jottacloud_refresh_{profile}"), loaded.to_string()] {
                let vault = store.get(&key).is_ok();
                let partition = partitions::resolve_credential_for_user(&store, first, &key)
                    .expect("read")
                    .is_some();
                let pending = PENDING_ROTATIONS
                    .lock()
                    .unwrap()
                    .keys()
                    .any(|(_, account)| account == &key);
                if vault || partition || pending {
                    wrong.push(format!(
                        "{profile}: {key} stored after the delete (vault {vault}, partition {partition}, pending {pending})"
                    ));
                }
            }
        }
        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// An unbound provider decided its rotation's owner after the exchange: a
    /// lookup that failed then stored the successor nowhere (Jotta had
    /// consumed the stored chain, so a dropped provider left only a new login
    /// to reconnect), and a failed lookup before the read skipped the pending
    /// successor and refreshed with the consumed predecessor. The owner is
    /// fixed when the connection begins: a lookup failing during the
    /// exchange changes nothing, the next connection refreshes with the
    /// successor, and one failing at the start refuses before anything is
    /// sent.
    #[test]
    fn an_unbound_rotation_keeps_the_owner_its_connection_began_with() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::an_unbound_rotation_keeps_the_owner_its_connection_began_with",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-unbound-owner-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-unbound-owner-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // Each exchange is recorded; the first answers only once released.
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel::<()>();
        let held = Arc::new(tokio::sync::Mutex::new(
            None::<tokio::sync::oneshot::Receiver<()>>,
        ));
        let (endpoint, server) = runtime.block_on(async {
            let (sent, held) = (sent.clone(), held.clone());
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |body: String| {
                    let (sent, held, arrived_tx) = (sent.clone(), held.clone(), arrived_tx.clone());
                    async move {
                        let rotated = format!("successor-{}", {
                            let mut sent = sent.lock().unwrap();
                            sent.push(body);
                            sent.len()
                        });
                        let _ = arrived_tx.send(());
                        if let Some(release) = held.lock().await.take() {
                            let _ = release.await;
                        }
                        axum::Json(serde_json::json!({
                            "access_token": "access", "refresh_token": rotated,
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let key = "jottacloud_refresh_unbound";
        let chain = |token: &str| {
            serde_json::json!({
                "refresh_token": token, "token_endpoint": endpoint, "username": "jotta-user",
            })
            .to_string()
        };
        partitions::store_credential_for_user(
            &store,
            first,
            key,
            "jottacloud_refresh",
            &chain("stored"),
        )
        .expect("store the chain");
        store
            .store(key, &chain("stored"))
            .expect("store the vault copy");
        let unbound = || {
            JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id("unbound")
        };
        let mut wrong = Vec::new();

        // The lookup fails while the exchange waits on Jotta.
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        *runtime.block_on(held.lock()) = Some(release_rx);
        let mut provider = unbound();
        let exchange = runtime.spawn(async move {
            let connected = provider.try_connect_with_refresh().await;
            (provider, connected)
        });
        arrived_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the exchange reached the endpoint");
        partitions::ACCOUNT_LOOKUP_FAILS.store(true, Ordering::SeqCst);
        release_tx.send(()).unwrap();
        let (provider, connected) = runtime.block_on(exchange).unwrap();
        partitions::ACCOUNT_LOOKUP_FAILS.store(false, Ordering::SeqCst);
        if !matches!(connected, Ok(true)) {
            wrong.push(format!("first connection: {connected:?}"));
        }
        drop(provider);
        // The lookup is back, the provider is gone: the next connection
        // refreshes with the successor.
        let mut provider = unbound();
        let reconnected = runtime.block_on(provider.try_connect_with_refresh());
        drop(provider);
        let second = sent.lock().unwrap().get(1).cloned();
        if !matches!(reconnected, Ok(true))
            || !second
                .as_deref()
                .is_some_and(|body| body.contains("successor-1"))
        {
            wrong.push(format!("reconnection: {reconnected:?}, sent {second:?}"));
        }

        // A pending successor and its consumed predecessor, and a lookup
        // failing before the read: refused before anything is sent.
        PENDING_ROTATIONS.lock().unwrap().insert(
            (None, key.to_string()),
            zeroize::Zeroizing::new(stamped(&chain("pending-successor"))),
        );
        partitions::ACCOUNT_LOOKUP_FAILS.store(true, Ordering::SeqCst);
        let before = sent.lock().unwrap().len();
        let mut provider = unbound();
        let refused = runtime.block_on(provider.try_connect_with_refresh());
        partitions::ACCOUNT_LOOKUP_FAILS.store(false, Ordering::SeqCst);
        let after: Vec<String> = sent.lock().unwrap()[before..].to_vec();
        if refused.is_ok() || !after.is_empty() {
            wrong.push(format!(
                "failed lookup at the start: {refused:?}, sent {after:?}"
            ));
        }
        let kept = PENDING_ROTATIONS
            .lock()
            .unwrap()
            .contains_key(&(None, key.to_string()));

        PENDING_ROTATIONS
            .lock()
            .unwrap()
            .retain(|(_, account), _| account != key);
        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert!(kept, "the pending successor is still there");
    }

    /// A connection with no profile (an unsaved one: the factory sets a
    /// profile only from `profile_id`) bound to an account that does not own
    /// the shared vault has no key of its own: the singleton is the legacy
    /// owner's. Its rotated chain was written nowhere, the write was taken
    /// for a success, and the pending successor was dropped, so the next
    /// connection sent the predecessor Jotta had consumed. Nothing is
    /// written now, the successor stays pending, and the next connection
    /// sends it. A connection with a profile next loads that pending
    /// singleton and writes only its own key: success is per key, so the
    /// singleton's newest successor stays pending too, and the last
    /// connection without a profile sends it.
    #[test]
    fn a_rotation_with_no_key_of_its_own_stays_pending_for_the_next_connection() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::a_rotation_with_no_key_of_its_own_stays_pending_for_the_next_connection",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-no-profile-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-no-profile-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let mut conn = partitions::open_or_init_cli().expect("partition DB");
        let root_key = store.derive_user_partition_wrapping_key();
        let second = partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
            .expect("create second account")
            .id;
        partitions::set_active_user(&conn, second).expect("activate the second account");
        assert_eq!(
            partitions::credential_owner_and_fallback(Some(second)).expect("owner"),
            (Some(second), false),
            "the second account does not own the shared vault"
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let (endpoint, server) = runtime.block_on(async {
            let sent = sent.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |body: String| {
                    let sent = sent.clone();
                    async move {
                        let rotated = format!("successor-{}", {
                            let mut sent = sent.lock().unwrap();
                            sent.push(body);
                            sent.len()
                        });
                        axum::Json(serde_json::json!({
                            "access_token": "access", "refresh_token": rotated,
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let key = "jottacloud_refresh";
        let chain = serde_json::json!({
            "refresh_token": "stored", "token_endpoint": endpoint, "username": "jotta-user",
        })
        .to_string();
        partitions::store_credential_for_user(&store, second, key, key, &chain)
            .expect("store the second account's chain");
        let no_profile = || {
            JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
        };
        let mut wrong = Vec::new();
        let mut provider = no_profile();
        let connected = runtime.block_on(provider.try_connect_with_refresh());
        drop(provider);
        if !matches!(connected, Ok(true)) {
            wrong.push(format!("first connection: {connected:?}"));
        }
        let pending = PENDING_ROTATIONS
            .lock()
            .unwrap()
            .contains_key(&(Some(second), key.to_string()));
        let vault = store.get(key).is_ok();
        // No profile, then a profile, then no profile again: each sends the
        // newest successor of the chain it loads.
        for (step, profile, expected) in [
            ("profile-bound", Some("bound"), "successor-1"),
            ("no profile again", None, "successor-2"),
        ] {
            let mut provider = no_profile();
            if let Some(profile) = profile {
                provider = provider.with_profile_id(profile);
            }
            let reconnected = runtime.block_on(provider.try_connect_with_refresh());
            drop(provider);
            let resent = sent.lock().unwrap().last().cloned();
            if !matches!(reconnected, Ok(true))
                || !resent
                    .as_deref()
                    .is_some_and(|body| body.contains(&format!("refresh_token={expected}&")))
            {
                wrong.push(format!(
                    "{step}: {reconnected:?}, sent {resent:?}, expected {expected}"
                ));
            }
        }
        let own =
            partitions::resolve_credential_for_user(&store, second, "jottacloud_refresh_bound")
                .expect("read")
                .is_some_and(|json| json.contains("successor-2"));
        if !own {
            wrong.push("profile-bound: its own key does not hold successor-2".to_string());
        }
        PENDING_ROTATIONS
            .lock()
            .unwrap()
            .retain(|(_, account), _| account != key && account != "jottacloud_refresh_bound");
        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert!(
            pending,
            "the successor is pending after the first connection"
        );
        assert!(!vault, "the successor reached the legacy owner's singleton");
    }

    /// A rotation this process could not persist is read ahead of the stored
    /// chain. Deleting the stored chain (a deleted profile, the vault's
    /// delete) left it in place, and the next connection refreshed with it
    /// and stored the authorization the user had removed. Every delete path
    /// drops it, and the vault's delete takes the partition copy too: the
    /// next connection finds no chain and sends no refresh.
    #[test]
    fn deleting_a_stored_chain_drops_its_pending_rotation() {
        use crate::credential_store::CredentialStore;
        use crate::user_partitions as partitions;
        use std::sync::{Arc, Mutex};
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "providers::jottacloud::tests::deleting_a_stored_chain_drops_its_pending_rotation",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = partitions::test_lock();
        let temporary = tempfile::TempDir::new().expect("temporary config");
        std::env::set_var("XDG_CONFIG_HOME", temporary.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("jotta-signout-test-pass").expect("bootstrap");
        CredentialStore::unlock_with_master("jotta-signout-test-pass", None).expect("unlock");
        let store = CredentialStore::from_cache().expect("cached vault");
        partitions::init_or_migrate_cli(&store).expect("init partitions");
        let conn = partitions::open_or_init_cli().expect("partition DB");
        let first = partitions::get_active_user(&conn)
            .expect("active user")
            .expect("first account")
            .id;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let sent = Arc::new(Mutex::new(Vec::<String>::new()));
        let (endpoint, server) = runtime.block_on(async {
            let sent = sent.clone();
            let app = axum::Router::new().route(
                "/token",
                axum::routing::post(move |body: String| {
                    let sent = sent.clone();
                    async move {
                        sent.lock().unwrap().push(body);
                        axum::Json(serde_json::json!({
                            "access_token": "access", "refresh_token": "rotated",
                            "expires_in": 3600,
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, server)
        });
        let chain = |token: &str| {
            serde_json::json!({
                "refresh_token": token, "token_endpoint": endpoint, "username": "jotta-user",
            })
            .to_string()
        };
        let bound = |profile: &str| {
            let mut provider = JottacloudProvider::new(JottacloudConfig {
                login_token: SecretString::from(String::new()),
                device: "Jotta".into(),
                mountpoint: "Archive".into(),
                initial_path: None,
            })
            .with_profile_id(profile);
            provider.set_credential_user(Some(first));
            provider
        };
        // "purged": a deleted profile (`purge_profile_secrets` with an active
        // account); "deleted": the vault's own delete (`delete_credential`,
        // for the account active now); "pending-only": a delete naming no
        // account, as `purge_profile_secrets` without one calls it, of a key
        // with nothing stored, only the rotation kept for no account. Every
        // path runs, so a failure names each one that went wrong.
        let mut wrong = Vec::new();
        for profile in ["purged", "deleted", "pending-only"] {
            // The first account owns the shared vault: its rotations, like
            // those of no account, are filed under `None`.
            let owner: Option<i64> = None;
            let key = format!("jottacloud_refresh_{profile}");
            if profile != "pending-only" {
                partitions::store_credential_for_user(
                    &store,
                    first,
                    &key,
                    "jottacloud_refresh",
                    &chain("stored"),
                )
                .expect("store the chain");
                store
                    .store(&key, &chain("stored"))
                    .expect("store the vault copy");
            }
            PENDING_ROTATIONS.lock().unwrap().insert(
                (owner, key.clone()),
                zeroize::Zeroizing::new(stamped(&chain("pending-rotation"))),
            );
            match profile {
                "purged" => partitions::delete_credential_for_user_dual(&store, first, &key),
                "deleted" => partitions::delete_credential_dual_as(
                    &store,
                    partitions::active_user_id_for_write().expect("active account"),
                    &key,
                ),
                _ => partitions::delete_credential_dual_as(&store, None, &key),
            }
            .unwrap();
            let kept = PENDING_ROTATIONS
                .lock()
                .unwrap()
                .contains_key(&(owner, key.clone()));
            let mut provider = bound(profile);
            let connected = runtime.block_on(provider.try_connect_with_refresh());
            let refreshed = std::mem::take(&mut *sent.lock().unwrap());
            if kept || matches!(connected, Ok(true)) || !refreshed.is_empty() {
                wrong.push(format!(
                    "{profile}: rotation kept {kept}, connected {connected:?}, sent {refreshed:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        server.abort();
        drop(runtime);
        CredentialStore::clear_cache();
    }

    #[test]
    fn a_spent_login_token_is_read_from_the_oauth_error_code() {
        let spent = super::token_exchange_refusal(
            r#"{"error":"invalid_grant","error_description":"Credenziali utente non valide"}"#,
        );
        assert!(
            matches!(&spent, super::ProviderError::AuthenticationFailed(m) if m.starts_with("Login token expired")),
            "{spent:?}"
        );
        let other = super::token_exchange_refusal(
            r#"{"error":"invalid_client","error_description":"Invalid user credentials"}"#,
        );
        assert!(
            matches!(&other, super::ProviderError::AuthenticationFailed(m) if m.starts_with("Token exchange failed")),
            "{other:?}"
        );
    }

    #[test]
    fn sync_namespace_identity_tracks_authenticated_account_and_discovered_mount() {
        let mut provider = test_provider();
        assert!(provider.sync_namespace_identity().is_none());
        provider.connected = true;
        let initial = provider.sync_namespace_identity().unwrap();
        provider.config.mountpoint = "Other".into();
        assert_ne!(provider.sync_namespace_identity().unwrap(), initial);
        provider.config.mountpoint = "Archive".into();
        provider.config.device = "OtherDevice".into();
        assert_ne!(provider.sync_namespace_identity().unwrap(), initial);
        provider.config.device = "Jotta".into();
        provider.username = "other-user".into();
        assert_ne!(provider.sync_namespace_identity().unwrap(), initial);
    }

    #[tokio::test]
    async fn probe_contract_jotta_does_not_report_a_failed_find_as_empty() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = hits.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move || {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { (axum::http::StatusCode::FORBIDDEN, "access denied") }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut p = test_provider();
        p.connected = true;
        p.token_expiry = Instant::now() + std::time::Duration::from_secs(3600);
        p.jfs_base_override = Some(format!("http://{addr}"));
        assert!(p.stat("/target").await.is_err());
        let outcome = p.find("/target", "*").await;
        server.abort();
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both probes reached JFS"
        );
        assert!(
            outcome.is_err(),
            "a refused scan is not an empty result: {outcome:?}"
        );
    }

    use super::*;

    #[test]
    fn a_refresh_with_no_answer_does_not_spend_the_login_token() {
        assert!(matches!(
            refresh_or_login_token(Err(ProviderError::Timeout)),
            Err(ProviderError::Timeout)
        ));
        assert!(matches!(
            refresh_or_login_token(Err(ProviderError::AuthenticationFailed(
                "Refresh token exchange failed: invalid_grant".into()
            ))),
            Ok(false)
        ));
        assert!(matches!(
            refresh_or_login_token(Err(ProviderError::ConnectionFailed(
                "jottacloud: the deletions of the stored refresh chain could not be read".into()
            ))),
            Err(ProviderError::ConnectionFailed(_))
        ));
        assert!(matches!(refresh_or_login_token(Ok(true)), Ok(true)));
        assert!(matches!(refresh_or_login_token(Ok(false)), Ok(false)));
    }

    /// JFS does not document whether `mv` onto a file swaps the two in one
    /// step, so a one-step replace cannot be claimed. The answer is no, so the
    /// callers that need one (CLI `edit`, MCP `remote_edit`, the crypt marker
    /// paths) refuse before they write.
    #[tokio::test]
    async fn jottacloud_does_not_claim_an_atomic_replace() {
        let mut p = test_provider();
        assert!(!p.supports_atomic_replace().await.unwrap());
        assert!(!p.replace_sets_aside());
    }

    /// A byte cut inside a multibyte character panics: masking must cut on a
    /// character boundary (an email or a name is not always ASCII).
    #[test]
    fn mask_credential_never_splits_a_character() {
        for value in [
            "aaé@example.com",
            "ééé@x.it",
            "abécdef",
            "日本語テスト",
            "a😀b@x",
        ] {
            let masked = mask_credential(value);
            assert!(masked.contains("***"), "{value} -> {masked}");
        }
    }

    /// The logged endpoint keeps scheme, host and path only: a secret in the
    /// query or in userinfo of a saved chain's token_endpoint is not
    /// printed.
    #[test]
    fn the_logged_endpoint_never_prints_its_query_or_userinfo() {
        let logged = endpoint_for_log(
            "https://user:s3cret-pw@jottacloud.com/oauth/token?client_secret=topsecret&x=1",
        );
        assert_eq!(logged, "https://jottacloud.com/oauth/token");
        assert!(!logged.contains("s3cret-pw"));
        assert!(!logged.contains("topsecret"));
        assert!(!logged.contains('@'));
        assert!(!logged.contains('?'));
        assert_eq!(endpoint_for_log("not a url"), "<unparseable>");
    }

    /// The sign-in key of a stored chain is its refresh token AND its token
    /// endpoint: an import repairing the endpoint under an unchanged token
    /// reads as a different key, while two reads of the same chain agree.
    #[test]
    fn the_signin_key_sees_a_repaired_endpoint_under_the_same_token() {
        let stored = serde_json::json!({
            "refresh_token": "rt-1",
            "token_endpoint": "https://jottacloud.com/oauth/token",
            "username": "u",
        })
        .to_string();
        let repaired = serde_json::json!({
            "refresh_token": "rt-1",
            "token_endpoint": "https://other.example.com/token",
            "username": "u",
        })
        .to_string();
        let key = chain_signin_key(Some(&stored));
        assert_eq!(key, chain_signin_key(Some(&stored)));
        assert_ne!(key, chain_signin_key(Some(&repaired)));
        assert!(chain_signin_key(None).is_empty());
        assert!(chain_signin_key(Some("{}")).is_empty());
    }

    /// A JFS double for `test_provider()` holding the files `a.txt` and
    /// `b.txt`, the folders `d` and `e`, `incomplete.txt`, whose upload has
    /// not completed, and `trashed.txt`, a file in the trash, in the mount
    /// root; a look at `busy.txt` answers 503 and one at `garbage.txt` a body
    /// that is not XML. Every POST (a move) succeeds. Returns a provider on
    /// it and every POST query.
    async fn provider_on_jfs() -> (
        JottacloudProvider,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let posts: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&posts);
        let app =
            axum::Router::new().fallback(axum::routing::any(move |req: axum::extract::Request| {
                let seen = Arc::clone(&seen);
                async move {
                    if req.method() == axum::http::Method::POST {
                        let query = urlencoding::decode(req.uri().query().unwrap_or(""))
                            .unwrap()
                            .to_string();
                        seen.lock().unwrap().push(query);
                        return "<file/>".into_response();
                    }
                    let file = |name: &str| {
                        format!(
                            "<file name=\"{name}\"><currentRevision><state>COMPLETED</state>\
                             <size>3</size></currentRevision></file>"
                        )
                    };
                    match req.uri().path() {
                        "/user123/Jotta/Archive/a.txt" => file("a.txt").into_response(),
                        "/user123/Jotta/Archive/b.txt" => file("b.txt").into_response(),
                        "/user123/Jotta/Archive/busy.txt" => (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            [(axum::http::header::RETRY_AFTER, "0")],
                        )
                            .into_response(),
                        "/user123/Jotta/Archive/d" | "/user123/Jotta/Archive/d/" => {
                            "<folder name=\"d\"><folders/><files/></folder>".into_response()
                        }
                        "/user123/Jotta/Archive/e" | "/user123/Jotta/Archive/e/" => {
                            "<folder name=\"e\"><folders/><files/></folder>".into_response()
                        }
                        "/user123/Jotta/Archive/incomplete.txt" => {
                            "<?xml version=\"1.0\"?><file name=\"incomplete.txt\">\
                             <latestRevision><state>INCOMPLETE</state></latestRevision></file>"
                                .into_response()
                        }
                        "/user123/Jotta/Archive/garbage.txt" => "not a JFS answer".into_response(),
                        "/user123/Jotta/Archive/trashed.txt" => {
                            "<file name=\"trashed.txt\" deleted=\"2026-09-26-T10:00:00Z\">\
                             <currentRevision><state>COMPLETED</state><size>3</size>\
                             </currentRevision></file>"
                                .into_response()
                        }
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        let mut provider = test_provider();
        provider.connected = true;
        provider.token_expiry = Instant::now() + std::time::Duration::from_secs(3600);
        provider.jfs_base_override = Some(format!("http://{addr}"));
        (provider, posts)
    }

    /// What JFS `mv` does with an existing destination is not documented,
    /// and the move went out without a look: onto a file it could replace
    /// it, onto a folder put the source inside it. A rename onto either is
    /// refused before any move.
    #[tokio::test]
    async fn rename_refuses_a_taken_destination_before_moving() {
        let (mut provider, posts) = provider_on_jfs().await;
        for to in ["/b.txt", "/d"] {
            let outcome = provider.rename("/a.txt", to).await;
            assert!(
                matches!(outcome, Err(ProviderError::AlreadyExists(_))),
                "{to}: {outcome:?}"
            );
        }
        {
            let seen_posts = posts.lock().unwrap().clone();
            assert!(seen_posts.is_empty(), "{:?}", seen_posts);
        }
        provider
            .rename("/a.txt", "/c.txt")
            .await
            .expect("free name");
        assert_eq!(posts.lock().unwrap().len(), 1);
    }

    /// A look that JFS refuses (here 503, after the retries) says nothing
    /// about the destination: it was read as NotFound, the name as free, and
    /// the move went out. The rename now fails closed and nothing is sent.
    #[tokio::test]
    async fn a_refused_look_fails_the_rename_closed() {
        let (mut provider, posts) = provider_on_jfs().await;
        let outcome = provider.rename("/a.txt", "/busy.txt").await;
        assert!(
            outcome.is_err() && !matches!(outcome, Err(ProviderError::NotFound(_))),
            "{outcome:?}"
        );
        {
            let seen_posts = posts.lock().unwrap().clone();
            assert!(seen_posts.is_empty(), "{:?}", seen_posts);
        }
        assert!(matches!(
            provider.stat("/gone.txt").await,
            Err(ProviderError::NotFound(_))
        ));
    }

    /// An upload that has not completed is not listed, so stat says it is
    /// not there, and `put --no-clobber` re-uploads it; only the look before
    /// a rename counts it as holding the name. A file in the trash, still
    /// answered at its old path, is not there for either, and a rename onto
    /// its name goes out.
    #[tokio::test]
    async fn stat_misses_an_incomplete_upload_and_a_trashed_file_is_free() {
        let (mut provider, posts) = provider_on_jfs().await;
        assert!(
            matches!(
                provider.stat("/incomplete.txt").await,
                Err(ProviderError::NotFound(_))
            ),
            "an upload in progress is not listed"
        );
        assert!(matches!(
            provider.stat("/trashed.txt").await,
            Err(ProviderError::NotFound(_))
        ));
        provider
            .rename("/a.txt", "/trashed.txt")
            .await
            .expect("a trashed file's name is free");
        assert_eq!(posts.lock().unwrap().len(), 1);
    }

    /// An upload that has not completed holds its name for `mv`, but `rm`
    /// did not see it (stat says it is not there), so nothing could free
    /// the name. `rm` now moves it to the trash like any file.
    #[tokio::test]
    async fn rm_frees_the_name_an_unfinished_upload_holds() {
        let (mut provider, posts) = provider_on_jfs().await;
        provider.delete("/incomplete.txt").await.expect("rm");
        let posts = posts.lock().unwrap().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(posts[0], "dl=true", "a file goes to the trash");
    }

    /// A 200 without a completed file read as NotFound: a file still being
    /// uploaded, or a body that is not a JFS answer, made the look report
    /// the name as free and the move went out. The first is a taken name,
    /// the second an error; neither sends a move.
    #[tokio::test]
    async fn a_look_that_finds_no_completed_file_is_not_a_free_name() {
        let (mut provider, posts) = provider_on_jfs().await;
        let incomplete = provider.rename("/a.txt", "/incomplete.txt").await;
        assert!(
            matches!(incomplete, Err(ProviderError::AlreadyExists(ref m)) if m.contains("has not completed") && m.contains("delete it")),
            "the error names what holds the name: {incomplete:?}"
        );
        let garbage = provider.rename("/a.txt", "/garbage.txt").await;
        assert!(
            garbage.is_err() && !matches!(garbage, Err(ProviderError::NotFound(_))),
            "{garbage:?}"
        );
        {
            let seen_posts = posts.lock().unwrap().clone();
            assert!(seen_posts.is_empty(), "{:?}", seen_posts);
        }
    }

    /// What `mvDir` does onto an existing folder is not documented: a
    /// replace of a folder over a folder sent it anyway. It is refused.
    #[tokio::test]
    async fn a_replace_of_a_folder_over_a_folder_sends_nothing() {
        let (mut provider, posts) = provider_on_jfs().await;
        let outcome = provider.replace("/d", "/e").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        {
            let seen_posts = posts.lock().unwrap().clone();
            assert!(seen_posts.is_empty(), "{:?}", seen_posts);
        }
    }

    /// `replace` keeps the move without the look (whatever JFS does with the
    /// file there), but never puts a file in place of a folder.
    #[tokio::test]
    async fn replace_moves_over_a_file_but_not_onto_a_folder() {
        let (mut provider, posts) = provider_on_jfs().await;
        let outcome = provider.replace("/a.txt", "/d").await;
        assert!(
            matches!(outcome, Err(ProviderError::AlreadyExists(_))),
            "{outcome:?}"
        );
        {
            let seen_posts = posts.lock().unwrap().clone();
            assert!(seen_posts.is_empty(), "{:?}", seen_posts);
        }
        provider.replace("/a.txt", "/b.txt").await.expect("replace");
        let posts = posts.lock().unwrap().clone();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(
            posts[0].starts_with("mv=") && posts[0].ends_with("/b.txt"),
            "{posts:?}"
        );
    }

    /// Upload a 300 KB file through the direct upload to a local fixture
    /// answering `status`; returns the outcome and the progress updates.
    async fn direct_upload_against_fixture(
        status: u16,
    ) -> (Result<(), ProviderError>, Vec<(u64, u64)>) {
        use crate::providers::upload_progress::fixture::{recorder, serve, temp_file, Route};
        let (base, server) = serve(vec![Route::post(
            "/user123/Jotta/Archive/f.dat",
            status,
            "",
        )])
        .await;
        let mut provider = test_provider();
        provider.connected = true;
        provider.token_expiry = Instant::now() + std::time::Duration::from_secs(3600);
        provider.upload_base_override = Some(base);
        let file = temp_file(300 * 1024);
        let (callback, updates) = recorder();
        let outcome = provider
            .upload(file.path().to_str().unwrap(), "/f.dat", Some(callback))
            .await;
        server.abort();
        let updates = updates.lock().unwrap().clone();
        (outcome, updates)
    }

    /// #368: the direct upload reported only the total after Jottacloud's
    /// answer. The bar now follows the bytes going out and reaches 100 only
    /// on success.
    #[tokio::test]
    async fn direct_upload_reports_real_progress() {
        use crate::providers::upload_progress::fixture::assert_real_progress;
        let (outcome, updates) = direct_upload_against_fixture(201).await;
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            updates.first(),
            Some(&(0, 300 * 1024)),
            "the bar opens at 0"
        );
        assert_real_progress(&updates, 300 * 1024, true);

        let (outcome, updates) = direct_upload_against_fixture(500).await;
        assert!(outcome.is_err());
        assert_real_progress(&updates, 300 * 1024, false);
    }

    #[test]
    fn a_name_keeps_its_leading_and_trailing_spaces() {
        // A name with a leading or trailing space is a name of its own, and a
        // name of spaces only is not the current folder.
        assert_eq!(JottacloudProvider::normalize_path("/ a"), "/ a");
        assert_eq!(JottacloudProvider::normalize_path("/a /b "), "/a /b ");
        let mut p = test_provider();
        p.current_path = "/Cloud".to_string();
        assert_eq!(p.resolve_path("   "), "/Cloud/   ");
        assert_eq!(p.resolve_path(" a"), "/Cloud/ a");
        assert_eq!(p.resolve_path("/a "), "/a ");
        // A leading backslash is the root, as normalize_path reads it.
        assert_eq!(p.resolve_path("\\docs\\a "), "/docs/a ");
        assert_eq!(p.resolve_path("sub\\a"), "/Cloud/sub/a");
    }

    fn test_provider() -> JottacloudProvider {
        let config = JottacloudConfig {
            login_token: SecretString::from("test-token".to_string()),
            device: "Jotta".to_string(),
            mountpoint: "Archive".to_string(),
            initial_path: None,
        };
        let mut p = JottacloudProvider::new(config);
        p.username = "user123".to_string();
        p
    }

    #[test]
    fn delete_param_never_sends_the_file_form_at_a_folder() {
        // #397: the file form fired at a folder took it out of the account
        // without ever filling the recycle bin.
        assert_eq!(JottacloudProvider::delete_param(false, false), "dl");
        assert_eq!(JottacloudProvider::delete_param(true, false), "dlDir");
        assert_eq!(JottacloudProvider::delete_param(false, true), "rm");
        assert_eq!(JottacloudProvider::delete_param(true, true), "rmDir");
    }

    #[test]
    fn normalize_path_trims_and_normalizes_separators() {
        assert_eq!(JottacloudProvider::normalize_path(""), "/");
        assert_eq!(JottacloudProvider::normalize_path("/"), "/");
        assert_eq!(JottacloudProvider::normalize_path("   "), "/   ");
        assert_eq!(JottacloudProvider::normalize_path("foo"), "/foo");
        assert_eq!(JottacloudProvider::normalize_path("/foo/bar/"), "/foo/bar");
        assert_eq!(JottacloudProvider::normalize_path(r"\foo\bar"), "/foo/bar");
    }

    #[test]
    fn split_path_handles_root_nested_and_bare() {
        assert_eq!(
            JottacloudProvider::split_path("/file.txt"),
            ("/".to_string(), "file.txt".to_string())
        );
        assert_eq!(
            JottacloudProvider::split_path("/a/b/file"),
            ("/a/b".to_string(), "file".to_string())
        );
        assert_eq!(
            JottacloudProvider::split_path("/onlyone"),
            ("/".to_string(), "onlyone".to_string())
        );
    }

    #[test]
    fn jfs_url_builds_canonical_path_with_device_and_mountpoint() {
        let p = test_provider();
        assert_eq!(p.jfs_url(""), format!("{}/user123/Jotta/Archive", JFS_BASE));
        assert_eq!(
            p.jfs_url("/folder/file.txt"),
            format!("{}/user123/Jotta/Archive/folder/file.txt", JFS_BASE)
        );
        assert_eq!(
            p.jfs_url("no-slash/path"),
            format!("{}/user123/Jotta/Archive/no-slash/path", JFS_BASE)
        );
    }

    #[test]
    fn trash_url_keeps_the_device_segment() {
        // Trash is a mountpoint of the device, a sibling of Archive. Without the
        // device segment JFS reads `Trash` as a device name, 404s, and the bin
        // reads as empty however many items are in it (#397).
        let p = test_provider();
        assert_eq!(p.trash_url(""), format!("{}/user123/Jotta/Trash", JFS_BASE));
        assert_eq!(
            p.trash_url("/photo.jpg"),
            format!("{}/user123/Jotta/Trash/photo.jpg", JFS_BASE)
        );
        // The mountpoint the profile browses never appears in a trash URL.
        assert!(!p.trash_url("/photo.jpg").contains("Archive"));
    }

    #[test]
    fn restore_from_trash_posts_cphash_on_the_original_mountpoint() {
        // File restore is rclone cphash on the original object, not a
        // move out of the Trash view and not ?restore=true (both live-failed).
        let p = test_provider();
        let url = p.restore_cphash_url("ehud-397-0420.txt");
        assert!(
            url.contains("/Jotta/Archive/ehud-397-0420.txt?cphash=true"),
            "cphash: {url}"
        );
        assert!(
            !url.contains("/Trash/"),
            "must not post at Trash view: {url}"
        );
        assert!(!url.contains("?mv="));
        assert!(!url.contains("?restore="));
        let xml = r#"<file name="ehud-397-0420.txt" deleted="2026-08-29-T13:45:33Z">
            <currentRevision>
                <size>28</size>
                <md5>9a6924f78982f7e759f371f08fb5d57e</md5>
                <created>2026-08-29-T13:44:54Z</created>
                <modified>2026-08-29-T13:44:54Z</modified>
            </currentRevision>
        </file>"#;
        let (size, md5, created, modified) =
            JottacloudProvider::parse_jfs_file_revision(xml).expect("revision");
        assert_eq!(size, 28);
        assert_eq!(md5, "9a6924f78982f7e759f371f08fb5d57e");
        assert!(created.contains("13:44:54"), "{created}");
        assert!(modified.contains("13:44:54"), "{modified}");

        let folder_xml = r#"<folder name="aeroftp-scratch-397">
            <files>
                <file name="child.txt">
                    <currentRevision>
                        <size>99</size>
                        <md5>aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</md5>
                    </currentRevision>
                </file>
            </files>
        </folder>"#;
        assert_eq!(
            JottacloudProvider::jfs_root_element(folder_xml).as_deref(),
            Some("folder")
        );
        assert!(
            JottacloudProvider::parse_jfs_file_revision(folder_xml).is_none(),
            "child revision must not leak into a folder restore"
        );
        assert_eq!(
            JottacloudProvider::jfs_root_element(xml).as_deref(),
            Some("file")
        );
        assert!(
            JottacloudProvider::jfs_root_file_is_tombstone(xml),
            "Ehud tombstone carries deleted="
        );
        let live = r#"<file name="ehud-397-0420.txt">
            <currentRevision>
                <size>99</size>
                <md5>bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb</md5>
                <created>2026-08-29-T14:00:00Z</created>
                <modified>2026-08-29-T14:00:00Z</modified>
            </currentRevision>
        </file>"#;
        assert!(
            !JottacloudProvider::jfs_root_file_is_tombstone(live),
            "live object at the original path must not feed cphash"
        );
        assert!(JottacloudProvider::parse_jfs_file_revision(live).is_some());
    }

    #[test]
    fn parse_trash_xml_uses_the_deleted_attribute_not_revision_mtime() {
        let xml = r#"<mountPoint name="Trash">
  <folders>
    <folder name="aeroftp-scratch-397" deleted="2026-08-29-T08:02:08Z" contextType="TRASH">
      <abspath>/user123/Jotta/Archive</abspath>
    </folder>
  </folders>
  <files>
    <file name="ehud-397-0420.txt" uuid="b363c7f6-53aa-49a3-a587-9cd346666a52" deleted="2026-08-29-T13:45:33Z" contextType="TRASH">
      <abspath>/user123/Jotta/Archive</abspath>
      <currentRevision>
        <modified>2026-08-29-T13:44:54Z</modified>
        <size>28</size>
      </currentRevision>
    </file>
  </files>
</mountPoint>"#;
        let entries = JottacloudProvider::parse_trash_xml(xml);
        assert_eq!(entries.len(), 2, "{entries:?}");
        let folder = entries.iter().find(|e| e.is_dir).expect("folder");
        assert_eq!(folder.name, "aeroftp-scratch-397");
        assert_eq!(folder.path, "/aeroftp-scratch-397");
        let folder_deleted = folder.modified.as_deref().expect("folder deleted-at");
        assert!(
            folder_deleted.contains("2026-08-29") && folder_deleted.contains("08:02"),
            "folder deleted attr, not missing: {folder_deleted}"
        );
        let file = entries.iter().find(|e| !e.is_dir).expect("file");
        assert_eq!(file.name, "ehud-397-0420.txt");
        assert_eq!(file.path, "/ehud-397-0420.txt");
        assert_eq!(file.size, 28);
        let file_deleted = file.modified.as_deref().expect("file deleted-at");
        assert!(
            file_deleted.contains("13:45"),
            "deleted attr wins over revision mtime 13:44: {file_deleted}"
        );
        assert!(!file_deleted.contains("13:44"), "{file_deleted}");
    }

    #[test]
    fn parse_trash_xml_keeps_the_original_parent_from_abspath() {
        let xml = r#"<mountPoint name="Trash">
  <folders>
    <folder name="vacation" deleted="2026-08-29-T08:02:08Z">
      <abspath>/user123/Jotta/Archive/photos</abspath>
    </folder>
  </folders>
  <files>
    <file name="img.jpg" deleted="2026-08-29-T13:45:33Z">
      <abspath>/user123/Jotta/Archive/photos/vacation</abspath>
      <currentRevision><size>1</size></currentRevision>
    </file>
  </files>
</mountPoint>"#;
        let entries = JottacloudProvider::parse_trash_xml(xml);
        let folder = entries.iter().find(|e| e.is_dir).expect("folder");
        assert_eq!(folder.path, "/photos/vacation");
        let file = entries.iter().find(|e| !e.is_dir).expect("file");
        assert_eq!(file.path, "/photos/vacation/img.jpg");
        assert_eq!(
            JottacloudProvider::trash_relative_path("/user123/Jotta/Archive", "root.txt"),
            "/root.txt"
        );
    }

    #[test]
    fn parse_trash_xml_accumulates_and_decodes_abspath_entities() {
        // `<abspath>…a&amp;b…</abspath>` is Text("…a") + GeneralRef("amp") +
        // Text("b…"). Assigning each Text overwrites the prefix and drops
        // the entity, so restore would hit `/b/x.txt` instead of `/a&b/x.txt`.
        let xml = r#"<mountPoint name="Trash">
  <folders>
    <folder name="vacation">
      <abspath>/user123/Jotta/Archive/photos/a&amp;b</abspath>
    </folder>
  </folders>
  <files>
    <file name="x.txt">
      <abspath>/user123/Jotta/Archive/photos/a&amp;b</abspath>
      <currentRevision><size>1</size></currentRevision>
    </file>
  </files>
</mountPoint>"#;
        let entries = JottacloudProvider::parse_trash_xml(xml);
        let folder = entries.iter().find(|e| e.is_dir).expect("folder");
        assert_eq!(folder.path, "/photos/a&b/vacation");
        let file = entries.iter().find(|e| !e.is_dir).expect("file");
        assert_eq!(file.path, "/photos/a&b/x.txt");
    }

    #[test]
    fn parse_trash_xml_keeps_spaces_around_an_entity_in_abspath() {
        // The accumulation is not enough on its own: quick-xml trims every
        // Text EVENT, not the node, so `Photos &amp; Videos` arrives as
        // Text("...Photos ") trimmed to "...Photos", GeneralRef -> "&",
        // Text(" Videos") trimmed to "Videos", and the pieces weld into
        // "Photos&Videos". The folder exists under its real name, so a
        // restore would GET a path that is not there.
        let xml = r#"<mountPoint name="Trash">
  <files>
    <file name="x.txt">
      <abspath>/user123/Jotta/Archive/Photos &amp; Videos</abspath>
      <currentRevision><size>1</size></currentRevision>
    </file>
  </files>
</mountPoint>"#;
        let entries = JottacloudProvider::parse_trash_xml(xml);
        let file = entries.iter().find(|e| !e.is_dir).expect("file");
        assert_eq!(file.path, "/Photos & Videos/x.txt");
    }

    #[test]
    fn parse_trash_xml_keeps_a_parent_name_that_ends_with_a_space() {
        // `reports ` and `reports` are two folders. The parent taken from
        // `<abspath>` was trimmed, so an entry deleted from `reports ` would
        // be restored to `reports`.
        let xml = r#"<mountPoint name="Trash">
  <folders>
    <folder name="q3">
      <abspath>/user123/Jotta/Archive/reports </abspath>
    </folder>
  </folders>
  <files>
    <file name="x.txt">
      <abspath>/user123/Jotta/Archive/reports </abspath>
      <currentRevision><size>1</size></currentRevision>
    </file>
  </files>
</mountPoint>"#;
        let entries = JottacloudProvider::parse_trash_xml(xml);
        let folder = entries.iter().find(|e| e.is_dir).expect("folder");
        assert_eq!(folder.path, "/reports /q3");
        let file = entries.iter().find(|e| !e.is_dir).expect("file");
        assert_eq!(file.path, "/reports /x.txt");
    }

    /// The revision scalars of a trashed file arrive in pieces around a
    /// reference too, and each piece used to replace the value: `1&#50;3`
    /// listed a size of 3, and the date lost everything before its `&#x5A;`.
    #[test]
    fn parse_trash_xml_keeps_entities_in_revision_scalars() {
        let xml = r#"<mountPoint name="Trash">
  <files>
    <file name="x.txt">
      <abspath>/user123/Jotta/Archive/reports</abspath>
      <currentRevision>
        <state>COMPLE&#84;ED</state>
        <modified>2026-09-01-T10:40:48&#x5A;</modified>
        <size> 1&#50;3 </size>
      </currentRevision>
    </file>
  </files>
</mountPoint>"#;
        let entries = JottacloudProvider::parse_trash_xml(xml);
        let file = entries.iter().find(|e| !e.is_dir).expect("file");
        assert_eq!(file.size, 123);
        assert_eq!(
            file.modified,
            Some(JottacloudProvider::parse_jotta_time(
                "2026-09-01-T10:40:48Z"
            ))
        );
    }

    #[test]
    fn parse_trash_xml_decodes_the_stored_names_of_the_parent() {
        // `reports% ` is stored as `reports％ ` and named so in `<abspath>`.
        // Kept encoded, the path was encoded again by `jfs_url`, and restore
        // or purge reached `reports‛％ `, another name.
        let xml = r#"<mountPoint name="Trash">
  <folders>
    <folder name="q3">
      <abspath>/user123/Jotta/Archive/reports％ /a：b</abspath>
    </folder>
  </folders>
  <files>
    <file name="x％.txt">
      <abspath>/user123/Jotta/Archive/reports％ </abspath>
      <currentRevision><size>1</size></currentRevision>
    </file>
  </files>
</mountPoint>"#;
        let entries = JottacloudProvider::parse_trash_xml(xml);
        let folder = entries.iter().find(|e| e.is_dir).expect("folder");
        assert_eq!(folder.path, "/reports% /a:b/q3");
        let file = entries.iter().find(|e| !e.is_dir).expect("file");
        assert_eq!(file.path, "/reports% /x%.txt");
        // Back to the stored names once, as the listing writes them.
        let url = test_provider().jfs_url(&file.path);
        assert!(
            url.ends_with("/reports%EF%BC%85%20/x%EF%BC%85.txt"),
            "{url}"
        );
    }

    #[test]
    fn rename_in_trash_builds_urls_that_stay_on_trash() {
        let p = test_provider();
        let dest = p.rename_in_trash_dest_jfs("renamed");
        assert_eq!(dest, "/user123/Jotta/Trash/renamed");
        let (file_url, dir_url) = p.trash_move_urls("old", &dest);
        assert!(file_url.contains("/Jotta/Trash/old?mv="), "{file_url}");
        assert!(dir_url.contains("/Jotta/Trash/old/?mvDir="), "{dir_url}");
        assert!(
            file_url.contains("Jotta%2FTrash%2Frenamed")
                || file_url.contains("%2Fuser123%2FJotta%2FTrash%2Frenamed"),
            "dest stays in Trash: {file_url}"
        );
        assert!(!file_url.contains("Archive"));
    }

    #[test]
    fn jfs_url_url_encodes_segments_for_special_chars() {
        // Names with `+`, `#`, `%`, ` `, `&` must be percent-encoded so the
        // server doesn't see `+` as space, `#` as fragment, etc.
        let p = test_provider();
        assert_eq!(
            p.jfs_url("/folder/a+b=c.txt"),
            format!("{}/user123/Jotta/Archive/folder/a%2Bb%3Dc.txt", JFS_BASE)
        );
        assert_eq!(
            p.jfs_url("/folder/cool#1.txt"),
            format!("{}/user123/Jotta/Archive/folder/cool%231.txt", JFS_BASE)
        );
        // `%` IS in Jottacloud's restricted table, so it is first reversibly
        // encoded to fullwidth `％` (U+FF05) and only then URL percent-encoded
        // (UTF-8 of U+FF05 = EF BC 85). `+`, `#`, `&`, ` ` above are NOT in the
        // table, so they are only URL-encoded.
        assert_eq!(
            p.jfs_url("/folder/100%.txt"),
            format!("{}/user123/Jotta/Archive/folder/100%EF%BC%85.txt", JFS_BASE)
        );
        // Slash separators must NOT be encoded; only segment contents.
        assert_eq!(
            p.jfs_url("/a&b/c d.txt"),
            format!("{}/user123/Jotta/Archive/a%26b/c%20d.txt", JFS_BASE)
        );
    }

    #[test]
    fn resolve_path_joins_relative_against_current_path() {
        let mut p = test_provider();
        p.current_path = "/pictures".to_string();
        assert_eq!(p.resolve_path("/abs"), "/abs");
        assert_eq!(p.resolve_path(""), "/pictures");
        assert_eq!(p.resolve_path("."), "/pictures");
        assert_eq!(p.resolve_path("child"), "/pictures/child");
    }

    #[test]
    fn parse_device_names_extracts_all_devices() {
        let xml = r#"<?xml version="1.0"?>
            <user>
              <devices>
                <device><name>Jotta</name></device>
                <device><name>LAPTOP-01</name></device>
                <device><name>iPhone</name></device>
              </devices>
            </user>"#;
        let names = JottacloudProvider::parse_device_names(xml);
        assert_eq!(names, vec!["Jotta", "LAPTOP-01", "iPhone"]);
    }

    /// LIVE-1 regression: a device/mountpoint name whose XML text is split
    /// around an entity must come back whole, not as trimmed fragments
    /// ("a &amp; b" must not become two names "a" and "b").
    #[test]
    fn parse_names_preserve_entity_adjacent_whitespace() {
        let xml = r#"<?xml version="1.0"?>
            <user>
              <devices>
                <device><name>Mum &amp; Dad</name></device>
              </devices>
            </user>"#;
        assert_eq!(
            JottacloudProvider::parse_device_names(xml),
            vec!["Mum & Dad"]
        );

        let xml_mp = r#"<device>
            <mountPoints><mountPoint><name>Tom &amp; Jerry</name></mountPoint></mountPoints>
        </device>"#;
        assert_eq!(
            JottacloudProvider::parse_mountpoint_names(xml_mp),
            vec!["Tom & Jerry"]
        );
    }

    #[test]
    fn parse_device_names_returns_empty_on_malformed_xml() {
        assert!(JottacloudProvider::parse_device_names("not-xml-at-all").is_empty());
        assert!(JottacloudProvider::parse_device_names("<empty/>").is_empty());
    }

    #[test]
    fn parse_mountpoint_names_extracts_name_attribute() {
        let xml = r#"<device>
            <mountPoint name="Archive"/>
            <mountPoint name="Sync"/>
            <mountPoint name="Shared"></mountPoint>
        </device>"#;
        let names = JottacloudProvider::parse_mountpoint_names(xml);
        assert_eq!(names, vec!["Archive", "Sync", "Shared"]);
    }

    #[test]
    fn parse_mountpoint_names_reads_the_live_child_element_shape() {
        // Captured from the live API (#397): the name is a child element, not an
        // attribute, and the previous attribute-only reader returned an empty
        // list here while the account clearly had mountpoints.
        let xml = r#"<device time="2026-07-27-T07:19:53Z">
          <name xml:space="preserve">Jotta</name>
          <user>4smczzcts33jjedcplkqrorq</user>
          <mountPoints>
            <mountPoint>
              <name xml:space="preserve">Archive</name>
              <size></size>
            </mountPoint>
            <mountPoint>
              <name xml:space="preserve">Sync</name>
            </mountPoint>
            <mountPoint>
              <name xml:space="preserve">Trash</name>
            </mountPoint>
          </mountPoints>
        </device>"#;
        let names = JottacloudProvider::parse_mountpoint_names(xml);
        assert_eq!(names, vec!["Archive", "Sync", "Trash"]);
        // The device's own <name> sits outside <mountPoints> and must not leak in.
        assert!(!names.contains(&"Jotta".to_string()));
    }

    #[test]
    fn parse_jotta_time_normalizes_nonstandard_format() {
        // Jottacloud uses "-T" separator: parse_jotta_time should strip it
        let out = JottacloudProvider::parse_jotta_time("2023-01-15-T10:30:45+0100");
        assert!(out.starts_with("2023-01-15"));
        // Fallback: string not parseable is returned cleaned (no "-T")
        let fallback = JottacloudProvider::parse_jotta_time("not-a-time");
        assert_eq!(fallback, "not-a-time");
    }

    /// Addendum to the 4.2.1 closeout: a time with an offset was formatted
    /// as the local time of that offset with a literal `Z`, so every file
    /// time the server sent with an offset was off by that offset, and sync
    /// compared against the wrong instant. It is converted to UTC first.
    #[test]
    fn parse_jotta_time_converts_an_offset_to_utc() {
        assert_eq!(
            JottacloudProvider::parse_jotta_time("2023-01-15-T10:30:45+0100"),
            "2023-01-15 09:30:45Z"
        );
        assert_eq!(
            JottacloudProvider::parse_jotta_time("2023-01-15-T00:30:45+0100"),
            "2023-01-14 23:30:45Z",
            "the date moves with the hour"
        );
        assert_eq!(
            JottacloudProvider::parse_jotta_time("2023-07-01-T08:00:00-0500"),
            "2023-07-01 13:00:00Z"
        );
        assert_eq!(
            JottacloudProvider::parse_jotta_time("2023-01-15T10:30:45+01:00"),
            "2023-01-15 09:30:45Z",
            "the RFC 3339 branch too"
        );
        assert_eq!(
            JottacloudProvider::parse_jotta_time("2024-03-04-T08:09:10Z"),
            "2024-03-04 08:09:10Z",
            "a UTC time is unchanged"
        );
    }

    #[test]
    fn parse_folder_xml_lists_folders_and_completed_files_skipping_deleted() {
        // Realistic JFS folder listing: a live subfolder, a deleted subfolder, a COMPLETED
        // file, an INCOMPLETE file (upload in progress), and a trashed file.
        let xml = r#"<folder name="Backup">
            <path>/Backup</path>
            <folders>
                <folder name="Photos"/>
                <folder name="Old" deleted="2020-01-01-T00:00:00Z"/>
            </folders>
            <files>
                <file name="report.pdf">
                    <currentRevision>
                        <number>1</number>
                        <state>COMPLETED</state>
                        <size>2048</size>
                        <md5>deadbeef</md5>
                        <mime>application/pdf</mime>
                        <modified>2024-03-04-T08:09:10Z</modified>
                    </currentRevision>
                </file>
                <file name="uploading.bin">
                    <currentRevision>
                        <state>INCOMPLETE</state>
                        <size>999</size>
                    </currentRevision>
                </file>
                <file name="trashed.txt">
                    <deleted>2020-01-01-T00:00:00Z</deleted>
                    <currentRevision>
                        <state>COMPLETED</state>
                        <size>5</size>
                    </currentRevision>
                </file>
                <file name="trashed-attr.jpg" uuid="88cec155-fbb0-41eb-82f1-341547d39526" deleted="2026-07-27-T07:23:35Z">
                    <currentRevision>
                        <state>COMPLETED</state>
                        <size>7</size>
                    </currentRevision>
                </file>
            </files>
        </folder>"#;

        let entries = JottacloudProvider::parse_folder_xml(xml, "/Backup");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();

        // Live folder present, deleted folder skipped.
        assert!(names.contains(&"Photos"), "live folder missing: {names:?}");
        assert!(!names.contains(&"Old"), "deleted folder must be skipped");
        // COMPLETED file present; INCOMPLETE and trashed files skipped.
        assert!(names.contains(&"report.pdf"), "completed file missing");
        assert!(
            !names.contains(&"uploading.bin"),
            "INCOMPLETE must be skipped"
        );
        assert!(
            !names.contains(&"trashed.txt"),
            "trashed file must be skipped"
        );
        // The live API tombstones a trashed file with a `deleted` *attribute*,
        // which only the folder branch used to honour (#397).
        assert!(
            !names.contains(&"trashed-attr.jpg"),
            "file tombstoned by attribute must be skipped"
        );

        let folder = entries.iter().find(|e| e.name == "Photos").unwrap();
        assert!(folder.is_dir);
        assert_eq!(folder.path, "/Backup/Photos");
        assert_eq!(folder.size, 0);

        let file = entries.iter().find(|e| e.name == "report.pdf").unwrap();
        assert!(!file.is_dir);
        assert_eq!(file.path, "/Backup/report.pdf");
        assert_eq!(file.size, 2048);
        assert_eq!(file.mime_type.as_deref(), Some("application/pdf"));
        assert_eq!(
            file.metadata.get("md5").map(|s| s.as_str()),
            Some("deadbeef")
        );
        assert!(file.modified.is_some());
    }

    #[test]
    fn parse_folder_xml_joins_root_base_path_and_tolerates_garbage() {
        // base_path "/" must not double the leading slash.
        let xml = r#"<folder name="root"><folders><folder name="Docs"/></folders></folder>"#;
        let entries = JottacloudProvider::parse_folder_xml(xml, "/");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "/Docs");

        // Garbage / empty bodies yield an empty list, never a panic.
        assert!(JottacloudProvider::parse_folder_xml("not xml at all", "/").is_empty());
        assert!(JottacloudProvider::parse_folder_xml("", "/").is_empty());
    }

    /// A scalar with an entity in it arrives in pieces around the reference.
    /// `<mime>` kept only the last piece, so a MIME parameter lost everything
    /// before its first `&amp;`; the pieces are joined, and the spaces next
    /// to a reference kept, before the value is trimmed once.
    #[test]
    fn parse_folder_xml_keeps_entities_in_element_text() {
        let xml = r#"<folder name="Docs">
            <files>
                <file name="notes.txt">
                    <currentRevision>
                        <state>COMPLE&#84;ED</state>
                        <size> 12 </size>
                        <mime>text/plain; name=&quot;A &amp; B&quot;</mime>
                        <md5>0123456789abcdef0123456789abcdef</md5>
                    </currentRevision>
                </file>
            </files>
        </folder>"#;

        let entries = JottacloudProvider::parse_folder_xml(xml, "/Docs");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].size, 12);
        assert_eq!(
            entries[0].mime_type.as_deref(),
            Some("text/plain; name=\"A & B\"")
        );
        assert_eq!(
            entries[0].metadata.get("md5").map(String::as_str),
            Some("0123456789abcdef0123456789abcdef")
        );
    }

    /// A station can hold two refresh chains for one profile (GUI per-profile,
    /// CLI singleton); a bound provider must try both, most specific first,
    /// and an unbound one only the singleton. A rotated token goes back to
    /// the key it came from as well as the provider's own key, so neither
    /// client is left reading a consumed value.
    #[test]
    fn refresh_chains_are_tried_in_order_and_rotations_reach_both_keys() {
        assert_eq!(
            JottacloudProvider::refresh_chain_candidates("srv_1"),
            vec![
                "jottacloud_refresh_srv_1".to_string(),
                "jottacloud_refresh".to_string()
            ]
        );
        assert_eq!(
            JottacloudProvider::refresh_chain_candidates(""),
            vec!["jottacloud_refresh".to_string()]
        );
        // Loaded from its own key: one write.
        assert_eq!(
            JottacloudProvider::refresh_persist_accounts("srv_1", None),
            vec!["jottacloud_refresh_srv_1".to_string()]
        );
        assert_eq!(
            JottacloudProvider::refresh_persist_accounts("srv_1", Some("jottacloud_refresh_srv_1")),
            vec!["jottacloud_refresh_srv_1".to_string()]
        );
        // Loaded from the singleton by a bound provider: both keys.
        assert_eq!(
            JottacloudProvider::refresh_persist_accounts("srv_1", Some("jottacloud_refresh")),
            vec![
                "jottacloud_refresh_srv_1".to_string(),
                "jottacloud_refresh".to_string()
            ]
        );
        // Unbound provider: only the singleton, whatever it was loaded from.
        assert_eq!(
            JottacloudProvider::refresh_persist_accounts("", Some("jottacloud_refresh")),
            vec!["jottacloud_refresh".to_string()]
        );
    }

    /// A credential mirrored into the user partition has TWO copies, and
    /// `resolve_active_credential` reads the partition one first. A file that
    /// mirrors a key must therefore also unmirror it wherever it deletes it,
    /// or every later read finds the dead value again (three Jotta exports
    /// in a row carried a refused chain this way). Pinned on every production
    /// caller of an entry point that writes or follows a partition copy (a
    /// mirror, or the conditional replace a chain rotation uses), found by
    /// reading the whole source tree, so a renamed entry point or a new caller
    /// cannot pass unseen. The import writers (`store_*_dual_as`) are outside
    /// it: what they store is taken back through the scan ledger or the
    /// profile purge, not by the file that imports. MEGA and 4shared store and
    /// delete raw and are outside it too.
    #[test]
    fn every_file_that_mirrors_a_credential_also_unmirrors_it() {
        const ENTRY_POINTS: [&str; 2] = [
            "mirror_credential_for_user_typed(",
            "replace_owner_aware_if_unchanged(",
        ];
        // A partition copy goes through an unmirror, or through the
        // conditional delete a refused chain uses.
        const UNMIRRORS: [&str; 2] = ["unmirror_", "delete_user_credential_where("];
        // The partition module defines the entry points and unmirrors itself.
        const CALLERS: [&str; 4] = [
            "providers/jottacloud.rs",
            "providers/oauth2.rs",
            "providers/proton_native/vault.rs",
            "user_partitions.rs",
        ];
        fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read the source tree") {
                let path = entry.expect("read a source entry").path();
                if path.is_dir() {
                    sources(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    out.push(path);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        sources(&root, &mut files);
        let mut callers = Vec::new();
        for path in files {
            let name = path
                .strip_prefix(&root)
                .expect("a file under src")
                .to_string_lossy()
                .replace('\\', "/");
            if name.ends_with("_tests.rs") || name.ends_with("/tests.rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).expect("read a source file");
            // Production code only: the unit tests sit in a trailing module.
            let production = src
                .find("#[cfg(test)]\nmod tests")
                .map_or(src.as_str(), |start| &src[..start]);
            let mirrors: usize = ENTRY_POINTS
                .iter()
                .map(|entry| {
                    production.matches(entry).count()
                        - production.matches(&format!("un{entry}")).count()
                        - production.matches(&format!("fn {entry}")).count()
                })
                .sum();
            if mirrors == 0 {
                continue;
            }
            assert!(
                UNMIRRORS.iter().any(|marker| production.contains(marker)),
                "{name} mirrors a credential and never unmirrors it: a raw delete leaves the partition copy alive"
            );
            callers.push(name);
        }
        callers.sort();
        assert_eq!(
            callers, CALLERS,
            "the production files that mirror a credential changed: check that each new one unmirrors, then list it"
        );
    }

    /// #397 / tracker #701 item 9: a trashed folder is purged with the
    /// hard-delete form on its ORIGINAL path, never on the Trash view, and
    /// only when that path answers with a tombstone. A live folder at the
    /// same path is refused, because the same POST would destroy it.
    #[test]
    fn trashed_folder_purge_goes_to_the_original_path_and_only_for_a_tombstone() {
        let p = test_provider();
        let url = p.purge_trashed_dir_url("aeroftp-397-purge");
        assert!(
            url.ends_with("/Jotta/Archive/aeroftp-397-purge?rmDir=true"),
            "{url}"
        );
        assert!(!url.contains("/Trash/"), "never the Trash view: {url}");

        let tombstone = r#"<folder name="x" deleted="2026-09-01-T10:41:34Z"><files/></folder>"#;
        assert_eq!(
            JottacloudProvider::trashed_folder_purge_decision(tombstone),
            Ok(())
        );
        let live = r#"<folder name="x"><files/></folder>"#;
        let refused = JottacloudProvider::trashed_folder_purge_decision(live).unwrap_err();
        assert!(refused.contains("LIVE"), "{refused}");
        let file = r#"<file name="x" deleted="2026-09-01-T10:41:34Z"/>"#;
        assert!(JottacloudProvider::trashed_folder_purge_decision(file).is_err());
        assert!(JottacloudProvider::trashed_folder_purge_decision("garbage").is_err());
    }

    #[test]
    fn file_purge_fallback_requires_the_root_file_to_be_a_tombstone() {
        assert_eq!(
            JottacloudProvider::trashed_entry_purge_param(
                r#"<file name="x" deleted="2026-09-06-T22:00:00Z"/>"#
            ),
            Ok("rm")
        );
        assert!(JottacloudProvider::trashed_entry_purge_param(
            r#"<file name="x"><revision deleted="2026-09-06-T22:00:00Z"/></file>"#
        )
        .unwrap_err()
        .contains("LIVE"));
        assert_eq!(
            JottacloudProvider::trashed_entry_purge_param(
                r#"<folder name="x" deleted="2026-09-06-T22:00:00Z"/>"#
            ),
            Ok("rmDir")
        );
        assert!(JottacloudProvider::trashed_entry_purge_param(r#"<folder name="x"/>"#).is_err());
        assert!(JottacloudProvider::trashed_entry_purge_param("garbage").is_err());
    }

    /// `purge_trash` answers `{"files":N,"folders":M}`; anything else is a
    /// parse error and never a confirmed zero.
    #[test]
    fn purge_trash_counts_are_parsed_strictly() {
        assert_eq!(
            JottacloudProvider::parse_purge_trash_counts(r#"{"files":0,"folders":2}"#).unwrap(),
            (0, 2)
        );
        for bad in [
            "not json",
            "",
            r#"{"files":0}"#,
            r#"{"files":"0","folders":2}"#,
            r#"{"files":-1,"folders":2}"#,
            r#"[]"#,
        ] {
            let err = JottacloudProvider::parse_purge_trash_counts(bad).unwrap_err();
            assert!(
                matches!(err, ProviderError::ParseError(_)),
                "{bad:?} -> {err:?}"
            );
        }
    }

    #[test]
    fn folder_tombstone_children_classify_live_and_deleted() {
        // Shape captured from the live API (#397): a trashed folder's listing
        // on the ORIGINAL mountpoint still serves every child, each stamped
        // with its own `deleted` attribute and, for files, the tombstone
        // revision carrying size/md5. Restored (live) children lose the
        // attribute; live folders collapse to an empty element.
        let xml = r#"<folder name="aeroftp-397-restore" deleted="2026-09-01-T10:41:34Z">
  <path>/user123/Jotta/Archive</path>
  <folders>
    <folder name="sub1" deleted="2026-09-01-T10:41:34Z">
      <abspath>/user123/Jotta/Archive/aeroftp-397-restore</abspath>
    </folder>
    <folder name="already-back"/>
  </folders>
  <files>
    <file name="root-file.txt" uuid="02d5df8e-b376-4f34-84f5-749925faf0e0" deleted="2026-09-01-T10:41:34Z">
      <abspath>/user123/Jotta/Archive/aeroftp-397-restore</abspath>
      <currentRevision>
        <number>1</number>
        <state>COMPLETED</state>
        <created>2026-09-01-T10:40:48Z</created>
        <modified>2026-09-01-T10:40:48Z</modified>
        <mime>text/plain</mime>
        <size>30</size>
        <md5>d84d3caf340bd500193971c9eecb7255</md5>
        <updated>2026-09-01-T10:41:11Z</updated>
      </currentRevision>
    </file>
    <file name="live.txt" uuid="7dd16aac-df5c-49e0-b4cc-b851e28f2493">
      <currentRevision>
        <size>24</size>
        <md5>c665afba7ca3625a6544034ca2341c19</md5>
        <created>2026-09-01-T10:40:48Z</created>
        <modified>2026-09-01-T10:40:48Z</modified>
      </currentRevision>
    </file>
  </files>
</folder>"#;
        let children = JottacloudProvider::parse_folder_tombstone_children(xml);
        assert_eq!(children.len(), 4, "{children:?}");
        assert_eq!(
            children[0],
            TombstoneChild::Folder {
                name: "sub1".to_string(),
                deleted: true
            }
        );
        assert_eq!(
            children[1],
            TombstoneChild::Folder {
                name: "already-back".to_string(),
                deleted: false
            },
            "live folders arrive as empty elements and must not be re-created"
        );
        match &children[2] {
            TombstoneChild::File {
                name,
                deleted,
                revision,
            } => {
                assert_eq!(name, "root-file.txt");
                assert!(deleted, "tombstoned file keeps its deleted stamp");
                let (size, md5, created, modified) = revision.clone().expect("tombstone revision");
                assert_eq!(size, 30);
                assert_eq!(md5, "d84d3caf340bd500193971c9eecb7255");
                assert_eq!(created, "2026-09-01-T10:40:48Z");
                assert_eq!(modified, "2026-09-01-T10:40:48Z");
            }
            other => panic!("expected file, got {other:?}"),
        }
        match &children[3] {
            TombstoneChild::File {
                name,
                deleted,
                revision,
            } => {
                assert_eq!(name, "live.txt");
                assert!(!deleted, "live child must land in already-present");
                assert!(revision.is_some());
            }
            other => panic!("expected file, got {other:?}"),
        }

        // Garbage yields no children, never a panic.
        assert!(JottacloudProvider::parse_folder_tombstone_children("junk").is_empty());
        assert!(JottacloudProvider::parse_folder_tombstone_children("").is_empty());
    }

    /// Any character of a revision scalar can arrive as a reference, and
    /// quick-xml hands the value over in pieces around it: `1&#50;3` was read
    /// as 3, and that size goes into the cphash restore request.
    #[test]
    fn revision_scalars_keep_their_entity_references() {
        let revision = r#"<currentRevision>
                <created>2026-09-01-T10:40:48Z</created>
                <modified>2026-09-01-T10:40:48&#x5A;</modified>
                <size>1&#50;3</size>
                <md5> d84d3caf340bd500&#49;93971c9eecb7255 </md5>
            </currentRevision>"#;
        let expected = (
            123,
            "d84d3caf340bd500193971c9eecb7255".to_string(),
            "2026-09-01-T10:40:48Z".to_string(),
            "2026-09-01-T10:40:48Z".to_string(),
        );

        let file =
            format!(r#"<file name="a.txt" deleted="2026-09-01-T10:41:34Z">{revision}</file>"#);
        assert_eq!(
            JottacloudProvider::parse_jfs_file_revision(&file),
            Some(expected.clone())
        );

        let folder = format!(
            r#"<folder name="f" deleted="2026-09-01-T10:41:34Z"><files>
                <file name="a.txt" deleted="2026-09-01-T10:41:34Z">{revision}</file>
            </files></folder>"#
        );
        assert_eq!(
            JottacloudProvider::parse_folder_tombstone_children(&folder),
            vec![TombstoneChild::File {
                name: "a.txt".to_string(),
                deleted: true,
                revision: Some(expected),
            }]
        );
    }

    #[test]
    fn root_folder_tombstone_detection() {
        let tombstoned = r#"<folder name="x" deleted="2026-09-01-T10:41:34Z"><files/></folder>"#;
        let live = r#"<folder name="x"><files/></folder>"#;
        let not_a_folder = r#"<file name="x" deleted="2026-09-01-T10:41:34Z"/>"#;
        assert!(JottacloudProvider::jfs_root_folder_is_tombstone(tombstoned));
        assert!(!JottacloudProvider::jfs_root_folder_is_tombstone(live));
        assert!(
            !JottacloudProvider::jfs_root_folder_is_tombstone(not_a_folder),
            "a file root is not a folder tombstone"
        );
        assert!(!JottacloudProvider::jfs_root_folder_is_tombstone("garbage"));
    }

    // ─── Live end-to-end regression for #397 folder restore ────────────
    //
    // This is the red→green proof: on v4.1.9 the folder branch of
    // `restore_from_trash` POSTs `?restore=true`, JFS answers 500, and this
    // test fails at the restore step. With the composed restore it passes.
    //
    // Run explicitly (never in CI):
    //   cargo test --release --lib live_restore_folder_tree_end_to_end -- --ignored --nocapture
    // Env: JOTTA_TEST_PROFILE (default "Jotta").
    //
    // The test builds a tree (root file, nested subfolders with one file per
    // level, one EMPTY subfolder), trashes it, restores it, byte-compares
    // every file, then restores a SECOND time to prove idempotence (nothing
    // re-restored, nothing duplicated, no error). It cleans up after itself.
    #[tokio::test]
    #[ignore = "live Jottacloud test; run explicitly"]
    async fn live_restore_folder_tree_end_to_end() {
        use crate::providers::{ProviderConfig, ProviderFactory, ProviderType};

        let profile_query =
            std::env::var("JOTTA_TEST_PROFILE").unwrap_or_else(|_| "Jotta".to_string());
        let status = crate::credential_store::CredentialStore::init().expect("vault init failed");
        if status == "MASTER_PASSWORD_REQUIRED" {
            let password = zeroize::Zeroizing::new(
                std::env::var("AEROFTP_MASTER_PASSWORD")
                    .expect("set AEROFTP_MASTER_PASSWORD for this master-mode test vault"),
            );
            crate::credential_store::CredentialStore::unlock_with_master(&password, None)
                .expect("test vault unlock failed");
        }
        let store = crate::credential_store::CredentialStore::from_cache().expect("vault not open");
        let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store)
            .expect("profile listing failed");
        let matched = profiles
            .iter()
            .find(|p| {
                p.get("name")
                    .and_then(|v| v.as_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(&profile_query))
            })
            .cloned()
            .expect("test profile not found");
        let profile_id = matched
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let raw = crate::user_partitions::resolve_active_credential(
            &store,
            &format!("server_{profile_id}"),
        )
        .ok()
        .flatten()
        .map(|s| s.to_string())
        .unwrap_or_default();
        let token = if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            v.get("password")
                .and_then(|x| x.as_str())
                .or_else(|| v.get("access_token").and_then(|x| x.as_str()))
                .unwrap_or("")
                .to_string()
        } else {
            raw.trim_matches('"').to_string()
        };
        assert!(!token.is_empty(), "no credential resolved for test profile");

        // Bind the profile id: the per-profile refresh-token key is the
        // partition-aware chain the GUI and the current CLI maintain, so it
        // stays valid across runs. The legacy singleton is a separate chain
        // (used by older installed binaries) and sharing values across
        // chains makes one rotation invalidate the other.
        let mut extra = std::collections::HashMap::new();
        extra.insert("profile_id".to_string(), profile_id);
        let config = ProviderConfig {
            name: "jotta-e2e".to_string(),
            provider_type: ProviderType::Jottacloud,
            host: "jfs.jottacloud.com".to_string(),
            port: Some(443),
            username: Some("token".to_string()),
            password: Some(token),
            initial_path: None,
            extra,
        };
        let mut boxed = ProviderFactory::create(&config).expect("provider create failed");
        // The GUI and CLI on this machine hold their own Jotta token chains
        // and refresh on their own schedule; a rotation race fails one
        // connect with invalid_grant. A fresh provider re-reads the newest
        // persisted token, so one retry absorbs the race.
        if let Err(e) = boxed.connect().await {
            eprintln!("first connect failed ({e}); retrying with a fresh provider");
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            boxed = ProviderFactory::create(&config).expect("provider create failed");
            boxed.connect().await.expect("connect failed after retry");
        }
        let p = boxed
            .as_any_mut()
            .downcast_mut::<JottacloudProvider>()
            .expect("downcast failed");

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let root = format!("aeroftp-397-e2e-{stamp}");
        let files: Vec<(String, Vec<u8>)> = vec![
            (format!("{root}/root.txt"), b"e2e root level\n".to_vec()),
            (
                format!("{root}/sub1/sub1.txt"),
                b"e2e sub1 level\n".to_vec(),
            ),
            (
                format!("{root}/sub1/sub2/deep.txt"),
                b"e2e deepest level\n".to_vec(),
            ),
        ];

        // Build the fixture.
        p.mkdir(&root).await.expect("mkdir root");
        p.mkdir(&format!("{root}/empty"))
            .await
            .expect("mkdir empty");
        p.mkdir(&format!("{root}/sub1")).await.expect("mkdir sub1");
        p.mkdir(&format!("{root}/sub1/sub2"))
            .await
            .expect("mkdir sub2");
        let tmp = std::env::temp_dir().join(format!("jotta-e2e-{stamp}"));
        tokio::fs::create_dir_all(&tmp).await.unwrap();
        for (remote, bytes) in &files {
            let local = tmp.join(remote.rsplit('/').next().unwrap());
            tokio::fs::write(&local, bytes).await.unwrap();
            p.upload(local.to_str().unwrap(), remote, None)
                .await
                .unwrap_or_else(|e| panic!("upload {remote} failed: {e}"));
        }

        // Trash the whole tree, then confirm the bin holds it.
        p.move_to_trash(&root).await.expect("move to trash");
        let trash = p.list_trash().await.expect("list trash");
        assert!(
            trash.iter().any(|e| e.name == root),
            "fixture must appear in trash: {trash:?}"
        );

        // THE restore under test.
        let report = p.restore_from_trash(&root).await.expect("FOLDER RESTORE");
        assert_eq!(
            report.files_restored, 3,
            "one file per level must be restored: {report:?}"
        );
        assert_eq!(report.files_already_present, 0, "{report:?}");
        assert_eq!(
            report.dirs_restored, 1,
            "the empty dir needs mkDir: {report:?}"
        );
        assert!(report.failed.is_empty(), "{report:?}");

        // Every file must be back with the exact bytes it had before.
        for (remote, bytes) in &files {
            let got = p
                .download_to_bytes(remote)
                .await
                .unwrap_or_else(|e| panic!("download restored {remote} failed: {e}"));
            assert_eq!(&got, bytes, "restored bytes differ for {remote}");
        }
        // The empty dir must be back too.
        let root_entries = p.list(&root).await.expect("list restored root");
        assert!(
            root_entries.iter().any(|e| e.is_dir && e.name == "empty"),
            "empty dir missing after restore: {root_entries:?}"
        );
        // The bin must no longer hold the fixture.
        let trash = p.list_trash().await.expect("list trash after restore");
        assert!(
            !trash.iter().any(|e| e.name == root),
            "fully restored folder must leave the bin: {trash:?}"
        );

        // Idempotence: a second restore changes nothing and fails nothing.
        let second = p
            .restore_from_trash(&root)
            .await
            .expect("second restore must not fail");
        assert_eq!(second.files_restored, 0, "{second:?}");
        assert_eq!(
            second.files_already_present, 3,
            "live children are counted apart, not re-restored: {second:?}"
        );
        assert_eq!(second.dirs_restored, 0, "{second:?}");
        assert!(second.failed.is_empty(), "{second:?}");

        // The follow-up also reports a file purge 404. Exercise both a root
        // child and a deeply nested child, and confirm file restore bytes
        // before purging. Never call empty_trash on the owner's account.
        for (remote, bytes) in &files {
            p.move_to_trash(remote)
                .await
                .expect("trash individual file");
            let report = p
                .restore_from_trash(remote)
                .await
                .expect("restore individual file");
            assert_eq!(report.files_restored, 1);
            assert_eq!(&p.download_to_bytes(remote).await.unwrap(), bytes);
            p.move_to_trash(remote)
                .await
                .expect("re-trash individual file");
            p.permanent_delete_from_trash(remote)
                .await
                .unwrap_or_else(|e| panic!("purge individual fixture {remote}: {e}"));
            assert!(
                !p.list_trash()
                    .await
                    .unwrap()
                    .iter()
                    .any(|entry| { entry.path.trim_start_matches('/') == remote }),
                "purged file still in trash: {remote}"
            );
        }

        // Cleanup: trash the tree again, then purge it for real. A trashed
        // FOLDER is purged with `?rmDir=true` on its ORIGINAL path (the Trash
        // view still 404s), measured 2026-09-01, so the fixture must leave
        // the bin and a leftover is a failure, not a log line.
        p.move_to_trash(&root).await.expect("cleanup move to trash");
        p.permanent_delete_from_trash(&root)
            .await
            .expect("purge of the trashed fixture folder");
        let trash = p.list_trash().await.expect("list trash after purge");
        assert!(
            !trash.iter().any(|e| e.name.trim_start_matches('/') == root),
            "purged fixture must be gone from the bin: {trash:?}"
        );
        let _ = tokio::fs::remove_dir_all(&tmp).await;
    }

    // ─── Live check of the purge guard and of empty_trash (#397, item 9) ──
    //
    // Run explicitly (never in CI):
    //   cargo test --release --lib live_purge_trashed_folder_and_guard -- --ignored --nocapture
    // Env: JOTTA_TEST_PROFILE (default "Jotta"). Test account only: the last
    // step empties the WHOLE trash of that account.
    #[tokio::test]
    #[ignore = "live Jottacloud test; run explicitly"]
    async fn live_purge_trashed_folder_and_guard() {
        use crate::providers::{ProviderConfig, ProviderFactory, ProviderType};

        let profile_query =
            std::env::var("JOTTA_TEST_PROFILE").unwrap_or_else(|_| "Jotta".to_string());
        crate::credential_store::CredentialStore::init().expect("vault init failed");
        let store = crate::credential_store::CredentialStore::from_cache().expect("vault not open");
        let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store)
            .expect("profile listing failed");
        let matched = profiles
            .iter()
            .find(|p| {
                p.get("name")
                    .and_then(|v| v.as_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(&profile_query))
            })
            .cloned()
            .expect("test profile not found");
        let profile_id = matched
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let raw = crate::user_partitions::resolve_active_credential(
            &store,
            &format!("server_{profile_id}"),
        )
        .ok()
        .flatten()
        .map(|s| s.to_string())
        .unwrap_or_default();
        let token = if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            v.get("password")
                .and_then(|x| x.as_str())
                .or_else(|| v.get("access_token").and_then(|x| x.as_str()))
                .unwrap_or("")
                .to_string()
        } else {
            raw.trim_matches('"').to_string()
        };
        // The refresh chain to use is selectable: the installed CLI rotates
        // the legacy singleton (`jottacloud_refresh`), a GUI-bound provider
        // the per-profile key. Default to the singleton; set
        // JOTTA_TEST_BIND_PROFILE=1 to bind the profile id instead.
        let mut extra = std::collections::HashMap::new();
        if std::env::var("JOTTA_TEST_BIND_PROFILE").is_ok() {
            extra.insert("profile_id".to_string(), profile_id);
        }
        let config = ProviderConfig {
            name: "jotta-purge".to_string(),
            provider_type: ProviderType::Jottacloud,
            host: "jfs.jottacloud.com".to_string(),
            port: Some(443),
            username: Some("token".to_string()),
            password: Some(token),
            initial_path: None,
            extra,
        };
        let mut boxed = ProviderFactory::create(&config).expect("provider create failed");
        boxed.connect().await.expect("connect failed");
        let p = boxed
            .as_any_mut()
            .downcast_mut::<JottacloudProvider>()
            .expect("downcast failed");

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let trashed = format!("aeroftp-397-purge-{stamp}");
        let live = format!("aeroftp-397-live-{stamp}");
        p.mkdir(&trashed).await.expect("mkdir trashed fixture");
        p.mkdir(&format!("{trashed}/sub")).await.expect("mkdir sub");
        p.mkdir(&live).await.expect("mkdir live fixture");

        // 1. A trashed folder purges through the original-path form.
        p.move_to_trash(&trashed).await.expect("move to trash");
        assert!(p
            .list_trash()
            .await
            .expect("list")
            .iter()
            .any(|e| e.name.trim_start_matches('/') == trashed));
        p.permanent_delete_from_trash(&trashed)
            .await
            .expect("PURGE OF A TRASHED FOLDER");
        assert!(
            !p.list_trash()
                .await
                .expect("list")
                .iter()
                .any(|e| e.name.trim_start_matches('/') == trashed),
            "the purged folder must leave the bin"
        );

        // 2. The same call at a LIVE folder is refused and the folder survives.
        let refused = p.permanent_delete_from_trash(&live).await;
        assert!(
            matches!(&refused, Err(ProviderError::ServerError(m)) if m.contains("LIVE")),
            "a live folder must be refused, got {refused:?}"
        );
        assert!(
            p.list("")
                .await
                .expect("list root")
                .iter()
                .any(|e| e.name == live),
            "the live folder must survive the refused purge"
        );

        // 3. empty_trash reports what it removed and the bin re-lists empty.
        // This step purges EVERY entry in the account's trash, not only the
        // fixtures, so it needs its own opt-in on top of the ignored test:
        // without JOTTA_TEST_ALLOW_EMPTY_TRASH=1 the fixture is purged one
        // by one instead and the whole-bin step is reported as skipped.
        p.move_to_trash(&live)
            .await
            .expect("trash the live fixture for cleanup");
        if std::env::var("JOTTA_TEST_ALLOW_EMPTY_TRASH").as_deref() == Ok("1") {
            let (files, folders) = p.empty_trash().await.expect("EMPTY TRASH");
            eprintln!("empty_trash: {files} file(s), {folders} folder(s)");
            assert!(
                folders >= 1,
                "the trashed fixture must be counted: {folders}"
            );
            assert!(
                p.list_trash().await.expect("list after empty").is_empty(),
                "bin must be empty"
            );
        } else {
            p.permanent_delete_from_trash(&live)
                .await
                .expect("purge the second fixture");
            eprintln!(
                "empty_trash step SKIPPED: set JOTTA_TEST_ALLOW_EMPTY_TRASH=1 to purge the whole bin"
            );
        }
    }
}

#[cfg(test)]
mod recorded_folder_fixture {
    use super::JottacloudProvider;

    #[test]
    fn parses_recorded_folder_listing() {
        let xml = include_str!("fixtures/quickxml/jotta-folder.xml");
        let entries = JottacloudProvider::parse_folder_xml(xml, "/Backup");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"Photos"), "{names:?}");
        assert!(names.contains(&"report.pdf"), "{names:?}");
        assert!(names.contains(&"a&b.pdf"), "{names:?}");
        assert!(!names.contains(&"Old"), "{names:?}");
        assert!(!names.contains(&"uploading.bin"), "{names:?}");
        let file = entries.iter().find(|e| e.name == "report.pdf").unwrap();
        assert_eq!(file.size, 2048);
        assert_eq!(file.path, "/Backup/report.pdf");
        let escaped = entries.iter().find(|e| e.name == "a&b.pdf").unwrap();
        assert_eq!(escaped.size, 9);
    }
}
