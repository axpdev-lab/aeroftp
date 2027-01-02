//! Connection pool for MCP server
//!
//! Reuses StorageProvider connections across tool calls instead of
//! creating a new TCP/TLS/SSH connection for each request (~200ms-5s saved).
//!
//! - `Arc<Mutex<Box<dyn StorageProvider>>>` because the trait uses `&mut self`
//! - Idle timeout eviction (default 5 min)
//! - Periodic cleanup in the server main loop

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::ai_core::credential_provider::{
    approved_target_unchanged, profile_identity, RemotePaths,
};
use crate::credential_store::CredentialStore;
use crate::profile_loader::{
    apply_local_bridge_credential_defaults, parse_server_credential, profile_connection_extra,
};
use crate::providers::{ProviderConfig, ProviderFactory, ProviderType, StorageProvider};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// A pooled connection with last-used timestamp (millis since pool creation)
/// and usage counters.
///
/// `last_used` was previously a `Mutex<Instant>`: meaning every pool read
/// serialized against every pool write across ALL pooled profiles. Replaced
/// with `AtomicU64` so hot-path reads are lock-free.
struct PooledConnection {
    provider: Arc<Mutex<Box<dyn StorageProvider>>>,
    last_used_ms: AtomicU64,
    profile_name: String,
    protocol: String,
    connected_at: DateTime<Utc>,
    auth_deadline: Option<i64>,
    requests_served: AtomicU64,
    /// What the profile connected to when this connection was opened: one
    /// opened before the profile was edited to another host is not reused.
    identity: Option<String>,
    /// The crypt overlay's notice when it was wrapped: entries in its folder
    /// whose names do not decrypt.
    crypt_notice: Option<String>,
    /// The folder this connection opened at (the profile as its connect
    /// settled it), what a relative remote path is read against.
    start_folder: String,
    /// The endpoint this connection opens (`jianguoyun_dav_folder::endpoint_of`
    /// of the profile it was built from), with its authentication mode.
    endpoint: Option<String>,
    login: VaultLogin,
    anonymous: bool,
    /// Where this connection lands, as its [`OpenedAt::destination`]: a
    /// reused connection reports the destination it was built for.
    destination: String,
    /// What the destination does not say, as the connection settled it
    /// ([`OpenedShape`]): a reused connection reports the same.
    shape: OpenedShape,
}

/// The login a vault connection authenticated with: the user name the saved
/// credential resolved to, which can differ from the profile's own field
/// (a credential that carries its user). Never printed: its `Debug` hides
/// the name, and no refusal spells it (review on #1712).
#[derive(Clone, PartialEq, Eq, Default)]
pub struct VaultLogin(pub Option<String>);

impl std::fmt::Debug for VaultLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "VaultLogin(<set>)"
        } else {
            "VaultLogin(None)"
        })
    }
}

/// What a vault connection was built to open beyond its profile id: the
/// login it authenticates with ([`VaultLogin`]) and where it lands
/// ([`crate::ai_core::credential_provider::connection_destination`], an
/// opaque digest), both read from the config the provider is built with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VaultTarget {
    pub login: VaultLogin,
    pub destination: String,
    /// [`crate::ai_core::credential_provider::ConnectionDestinations::literal`].
    pub literal_destination: String,
    /// The enabled crypt overlay binding of the profile this target was read
    /// from ([`crate::ai_core::credential_provider::overlay_binding`], null
    /// without one): the binding the destination carries, and the one the
    /// overlay unlock must find again in the profile it reads
    /// (`resolve_overlay_secrets_in`).
    pub overlay: serde_json::Value,
}

/// Where a provider handed out by [`ConnectionPool::get_provider_opened`]
/// opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedAt {
    /// The id of the saved profile the call resolved to: a server named by
    /// name, by id or by a homonym's index is one profile.
    pub profile_id: String,
    /// The folder the connection opened at.
    pub start_folder: String,
    /// True when this call made the connection and its connect (the
    /// Jianguoyun `dav` probe) moved the start folder away from the one the
    /// saved profile named when the call began.
    pub moved_by_this_connect: bool,
    /// The endpoint the connection opens, as
    /// [`crate::jianguoyun_dav_folder::endpoint_of`] spells it: the same
    /// start folder on another endpoint is another tree.
    pub endpoint: Option<String>,
    /// The login the connection authenticated with ([`VaultLogin`]): two
    /// accounts on one endpoint at one folder are two trees.
    pub login: VaultLogin,
    /// Whether the connection skips authentication
    /// ([`crate::jianguoyun_dav_folder::anonymous`]): an anonymous session
    /// can see another tree than the account's at the same folder.
    pub anonymous: bool,
    /// Where the connection lands
    /// ([`crate::ai_core::credential_provider::connection_destination`]):
    /// two WebDAV collections of one host, or two buckets of one endpoint,
    /// at the same start folder with the same login are two trees.
    pub destination: String,
    /// How the destination is to be read ([`OpenedShape`]).
    pub shape: OpenedShape,
}

/// What a sync preview needs of a connection beside its destination digest.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpenedShape {
    /// How the provider reads remote paths: the key a sync is recorded under.
    pub paths: RemotePaths,
    /// What the address opened serves.
    pub served: Served,
    /// [`crate::ai_core::credential_provider::ConnectionDestinations::literal`].
    pub literal_destination: String,
}

/// What the address a connection opened serves. A WebDAV address answers as
/// a file or as a folder, and which one only the connect's discovery says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Served {
    /// A folder, or a provider with no file mode.
    #[default]
    Directory,
    /// A single file (`StorageProvider::serves_single_file`).
    File,
    /// A WebDAV connection that has not connected yet.
    Unknown,
}

/// Process-wide monotonic anchor used to convert `Instant` to a 64-bit
/// millisecond delta that fits in `AtomicU64`. Cheaper than a system time
/// conversion for every pool operation.
static POOL_EPOCH: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

#[inline]
fn now_ms() -> u64 {
    Instant::now().duration_since(*POOL_EPOCH).as_millis() as u64
}

pub(crate) fn authentication_current(deadline: Option<i64>, now: i64) -> bool {
    deadline.is_none_or(|deadline| deadline > now)
}

/// Connection pool keyed by profile ID.
pub struct ConnectionPool {
    connections: Mutex<HashMap<String, PooledConnection>>,
    max_connections: usize,
    idle_timeout: Duration,
}

impl ConnectionPool {
    pub fn new(max_connections: usize, idle_timeout: Duration) -> Self {
        Self {
            connections: Mutex::new(HashMap::new()),
            max_connections,
            idle_timeout,
        }
    }

    /// Maximum number of simultaneous pooled connections.
    pub fn max_size(&self) -> usize {
        self.max_connections
    }

    /// Idle timeout applied to each pooled connection.
    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    /// Get a cloned Arc to the provider Mutex for the given server.
    /// Reuses a pooled connection if available, otherwise creates a new one.
    /// The returned Arc can be locked independently of the pool's connections lock.
    pub async fn get_provider(
        &self,
        server_query: &str,
    ) -> Result<Arc<Mutex<Box<dyn StorageProvider>>>, String> {
        self.get_provider_expecting(server_query, None).await
    }

    /// [`Self::get_provider`] for a call approved while the profile connected
    /// to `expected` ([`crate::ai_core::ServerProfile::connection_identity`]):
    /// a profile that connects elsewhere now is refused, and a pooled
    /// connection is reused only when it was opened to what the profile names
    /// now. A call approved for one host never writes to another.
    pub async fn get_provider_expecting(
        &self,
        server_query: &str,
        expected: Option<&str>,
    ) -> Result<Arc<Mutex<Box<dyn StorageProvider>>>, String> {
        self.get_provider_opened(server_query, expected)
            .await
            .map(|(provider, _)| provider)
    }

    /// [`Self::get_provider_expecting`], with where the provider opens: a
    /// caller that previews and then applies a change reads whether both
    /// ran against the same folder.
    pub async fn get_provider_opened(
        &self,
        server_query: &str,
        expected: Option<&str>,
    ) -> Result<(Arc<Mutex<Box<dyn StorageProvider>>>, OpenedAt), String> {
        self.get_provider_admitted(server_query, expected, |_| Ok(()))
            .await
    }

    /// [`Self::get_provider_opened`] for a caller that may refuse the
    /// connection by where it opens (`admit`, the sync handler's check of
    /// the preview's identity). `admit` reads the [`OpenedAt`] of a pooled
    /// connection before it is handed out, and of a new one before its
    /// `connect` and before the crypt overlay is unlocked: a refused call
    /// sends no request of its own to the remote, so the overlay never
    /// writes its marker (or anything else) on a tree the caller refuses
    /// (review on #1712, comment 4900143291). A new WebDAV connection is
    /// admitted twice: before its connect with the address mode unknown
    /// ([`Served::Unknown`]), then right after the connect's discovery, still
    /// before the overlay unlock, with the mode the server answered. A pooled
    /// connection is admitted once, with the mode it was opened with.
    pub async fn get_provider_admitted(
        &self,
        server_query: &str,
        expected: Option<&str>,
        admit: impl Fn(&OpenedAt) -> Result<(), String>,
    ) -> Result<(Arc<Mutex<Box<dyn StorageProvider>>>, OpenedAt), String> {
        let (profile_id, identity, saved_start) = resolve_profile_target(server_query)?;
        approved_target_unchanged(server_query, expected, identity.as_deref())?;

        // Expired authentication is never returned from a hot pooled session,
        // nor a connection opened before the profile was edited.
        let expired = {
            let mut conns = self.connections.lock().await;
            if let Some(entry) = conns.get(&profile_id) {
                if entry.identity == identity
                    && authentication_current(entry.auth_deadline, Utc::now().timestamp())
                {
                    let opened = OpenedAt {
                        profile_id: profile_id.clone(),
                        start_folder: entry.start_folder.clone(),
                        moved_by_this_connect: false,
                        endpoint: entry.endpoint.clone(),
                        login: entry.login.clone(),
                        anonymous: entry.anonymous,
                        destination: entry.destination.clone(),
                        shape: entry.shape.clone(),
                    };
                    admit(&opened)?;
                    entry.last_used_ms.store(now_ms(), Ordering::Relaxed);
                    entry.requests_served.fetch_add(1, Ordering::Relaxed);
                    return Ok((Arc::clone(&entry.provider), opened));
                }
            }
            // Existing users of the old Arc may finish; a new request gets a fresh token.
            conns.remove(&profile_id)
        };
        if let Some(entry) = expired {
            tokio::spawn(async move {
                disconnect_outside_lock(entry).await;
            });
        }

        // Create new connection, by the id resolved above and only while the
        // profile still connects where it did then.
        let mut connect_secrets: zeroize::Zeroizing<Option<Vec<String>>> =
            zeroize::Zeroizing::new(Some(Vec::new()));
        let (provider, name, protocol, auth_deadline, saved_profile, saved_user, _settled, target) =
            create_provider_from_vault_with_secrets(
                &profile_id,
                identity.as_deref(),
                expected,
                &mut connect_secrets,
            )
            .await?;
        let VaultTarget {
            login,
            destination,
            literal_destination,
            overlay,
        } = target;
        // How the provider reads paths, and what its address serves: known
        // from the type for every provider but WebDAV, whose address answers
        // as a file or a folder only once connected.
        let provider_type = provider.provider_type();
        let shape = OpenedShape {
            paths: RemotePaths::of(provider_type),
            served: if provider_type == ProviderType::WebDav {
                Served::Unknown
            } else {
                Served::Directory
            },
            literal_destination,
        };
        // What this connection opens: the profile as the probe settled it.
        let identity = profile_identity(&saved_profile);
        let start_folder = profile_initial_path(&saved_profile);
        let (endpoint, _username) = crate::jianguoyun_dav_folder::endpoint_of(&saved_profile);
        let anonymous = crate::jianguoyun_dav_folder::anonymous(&saved_profile);
        let mut opened = OpenedAt {
            profile_id: profile_id.clone(),
            moved_by_this_connect: start_folder != saved_start,
            start_folder: start_folder.clone(),
            endpoint: endpoint.clone(),
            login: login.clone(),
            anonymous,
            destination: destination.clone(),
            shape,
        };
        // Before any request of the connection itself: its connect, then the
        // overlay unlock, which may publish a missing marker.
        admit(&opened)?;
        let mut connected = provider;
        let connect_result = connected.connect().await;
        if connect_result.is_err() {
            let now = crate::credential_store::CredentialStore::from_cache()
                .ok_or_else(|| "Credential vault not open".to_string())
                .and_then(|store| {
                    let scope = crate::profile_auth::AuthScope {
                        store: &store,
                        user_id: saved_user,
                    };
                    crate::profile_auth::saved_sign_in_secrets(&scope, &saved_profile)
                });
            *connect_secrets = with_renewed_secrets(connect_secrets.take(), now);
        }
        let connect_result = connect_or_scrubbed_error(
            async { connect_result },
            connect_secrets.as_deref(),
            server_query,
        )
        .await;
        drop(connect_secrets);
        connect_result?;
        // The discovery of the connect said whether the address serves a
        // file or a folder: admitted again with that, before the overlay
        // unlock, the pool entry and the sync.
        if opened.shape.served == Served::Unknown {
            opened.shape.served = if connected.serves_single_file() {
                Served::File
            } else {
                Served::Directory
            };
            admit(&opened)?;
        }
        #[cfg(test)]
        tests::after_the_connect();

        // Crypt-overlay chokepoint (Phase 2 T2.2): wrap the connected provider
        // fail-closed when the saved profile carries an enabled binding, so the
        // entire MCP/agent remote backend (upload/download/transfer/transfer_tree/
        // mkdir/rename/touch + read/search/hashsum/dedupe/sync_doctor/reconcile,
        // all routed through `McpRemoteBackend::with_provider` -> this pool)
        // presents plaintext paths and encrypts content. The anchor is the
        // profile's own (`profile_overlay_scope`), as on every surface.
        // Reuses the same `OverlayUnlockParams` that MCP Compare builds via
        // `resolve_overlay_secrets`. Fail-closed: a bound profile with no usable
        // secret returns Err and the raw provider is never pooled.
        // Read against the binding the admission compared: a profile whose
        // overlay moved while the connection was made is refused here,
        // before the unlock publishes anything, never opened on the new one.
        let overlay_read = overlay_secrets_admitted(&profile_id, saved_user, &overlay);
        let (connected, crypt_notice) = match overlay_read {
            Ok(Some((params, password, salt, keyfile_digest))) => {
                // Tier 1 keyfile second factor: the digest comes resolved
                // (fail-closed) from resolve_overlay_secrets, so a keyfile
                // vault is never unlocked password-only.
                // Under the account the secrets were read from (review on
                // #1712): the overlay's metadata reads and backfill writes
                // never follow an account activated since.
                let mut wrapped =
                    crate::crypt_overlay_provider::wrap_provider_with_overlay_for_account(
                        connected,
                        Some(&params),
                        &password,
                        &salt,
                        keyfile_digest.as_ref(),
                        saved_user,
                    )
                    .await
                    .map_err(|e| {
                        format!("Crypt overlay unlock failed for '{}': {}", server_query, e)
                    })?;
                // Informational only: the connection is pooled either way.
                let notice =
                    crate::crypt_overlay_provider::overlay_undecrypted_note(wrapped.as_mut()).await;
                if let Some(notice) = notice.as_deref() {
                    eprintln!("[mcp-pool] {name}: {notice}");
                }
                (wrapped, notice)
            }
            Ok(None) => (connected, None),
            Err(e) => return Err(e),
        };

        let arc = Arc::new(Mutex::new(connected));

        let entry = PooledConnection {
            provider: Arc::clone(&arc),
            last_used_ms: AtomicU64::new(now_ms()),
            profile_name: name,
            protocol,
            connected_at: Utc::now(),
            auth_deadline,
            requests_served: AtomicU64::new(1),
            identity,
            crypt_notice,
            start_folder,
            endpoint,
            login,
            anonymous,
            destination,
            shape: opened.shape.clone(),
        };

        // Evict oldest if at capacity. Candidates are selected inside the map
        // lock but the actual `disconnect().await` is done outside: otherwise
        // one hung SFTP provider freezes every pool read.
        let victim = {
            let mut conns = self.connections.lock().await;
            if conns.len() >= self.max_connections {
                pick_lru_victim(&conns).and_then(|id| conns.remove(&id))
            } else {
                None
            }
        };
        if let Some(entry) = victim {
            disconnect_outside_lock(entry).await;
        }

        let mut conns = self.connections.lock().await;
        conns.insert(profile_id, entry);

        Ok((arc, opened))
    }

    /// Invalidate a pooled connection after a transport-level error without
    /// blocking on its graceful disconnect.
    ///
    /// This is the recovery path for MCP tool calls that hit "Data connection
    /// is already open", "broken pipe", `NotConnected`, etc. The pool entry
    /// is removed synchronously so the next `get_provider()` call opens a
    /// fresh connection, and the old provider's `disconnect()` is best-effort
    /// in a detached task: we do not want a hung FTP socket to stall the
    /// retry.
    ///
    /// Returns the profile name that was evicted, or `None` if nothing matched.
    pub async fn invalidate(&self, server_query: &str) -> Option<String> {
        let entry = {
            let mut conns = self.connections.lock().await;
            let matched_id = self.match_entry_id(&conns, server_query);
            match matched_id {
                Some(id) => conns.remove(&id),
                None => None,
            }
        }?;
        let name = entry.profile_name.clone();
        // Fire-and-forget disconnect. A previously broken connection can take
        // tens of seconds to error out on .disconnect(); awaiting it would
        // defeat the purpose of fast recovery.
        tokio::spawn(async move {
            disconnect_outside_lock(entry).await;
        });
        Some(name)
    }

    /// Insert a provider without opening the vault or dialing a server.
    /// Tests use it to prove [`Self::invalidate`] removes the entry.
    #[cfg(test)]
    pub(crate) async fn insert_for_test(
        &self,
        profile_id: &str,
        profile_name: &str,
        provider: Box<dyn StorageProvider>,
    ) -> Arc<Mutex<Box<dyn StorageProvider>>> {
        let arc = Arc::new(Mutex::new(provider));
        let entry = PooledConnection {
            provider: Arc::clone(&arc),
            last_used_ms: AtomicU64::new(now_ms()),
            profile_name: profile_name.to_string(),
            protocol: "probe".to_string(),
            connected_at: Utc::now(),
            auth_deadline: None,
            requests_served: AtomicU64::new(0),
            identity: None,
            crypt_notice: None,
            start_folder: "/".to_string(),
            endpoint: None,
            login: VaultLogin::default(),
            anonymous: false,
            destination: String::new(),
            shape: OpenedShape::default(),
        };
        self.connections
            .lock()
            .await
            .insert(profile_id.to_string(), entry);
        arc
    }

    /// Resolve `server_query` to the matching pool entry id, matching by id
    /// (case-sensitive) then profile name (case-insensitive equal, then
    /// case-insensitive substring). Shared between `close_one` and
    /// `invalidate` so lookups stay consistent.
    fn match_entry_id(
        &self,
        conns: &HashMap<String, PooledConnection>,
        server_query: &str,
    ) -> Option<String> {
        let query_lower = server_query.to_lowercase();
        conns
            .iter()
            .find(|(id, entry)| {
                id.as_str() == server_query || entry.profile_name.to_lowercase() == query_lower
            })
            .map(|(id, _)| id.clone())
            .or_else(|| {
                conns
                    .iter()
                    .find(|(_, entry)| entry.profile_name.to_lowercase().contains(&query_lower))
                    .map(|(id, _)| id.clone())
            })
    }

    /// Explicitly close a single pooled connection. Returns the profile name
    /// that was evicted, or `None` if no connection matched.
    ///
    /// Accepts either the profile id or the profile name (case-insensitive).
    pub async fn close_one(&self, server_query: &str) -> Option<String> {
        let entry = {
            let mut conns = self.connections.lock().await;
            let id = self.match_entry_id(&conns, server_query)?;
            conns.remove(&id)?
        };
        let name = entry.profile_name.clone();
        // Disconnect outside the pool lock so a hung network does not stall
        // every other pool operation.
        disconnect_outside_lock(entry).await;
        Some(name)
    }

    /// Remove idle connections older than the timeout. Entries currently in
    /// use (strong_count > 1 on the provider Arc) are spared: otherwise a
    /// long-running upload could be disconnected mid-transfer. This is the
    /// same invariant used by `r2d2`/`bb8`.
    pub async fn evict_idle(&self) {
        let timeout = self.idle_timeout;
        let victims = {
            let mut conns = self.connections.lock().await;
            let now_ms = now_ms();
            let timeout_ms = timeout.as_millis() as u64;
            let victim_ids: Vec<String> = conns
                .iter()
                .filter_map(|(id, entry)| {
                    let last_ms = entry.last_used_ms.load(Ordering::Relaxed);
                    let idle_ms = now_ms.saturating_sub(last_ms);
                    if idle_ms > timeout_ms && Arc::strong_count(&entry.provider) == 1 {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect();
            victim_ids
                .into_iter()
                .filter_map(|id| conns.remove(&id))
                .collect::<Vec<_>>()
        };

        // Disconnect outside the lock.
        for entry in victims {
            let name = entry.profile_name.clone();
            disconnect_outside_lock(entry).await;
            eprintln!("[mcp-pool] evicted idle connection: {}", name);
        }
    }

    /// Get pool status for the `aeroftp://connections` resource.
    ///
    /// Exposes the pooled connection set with full metadata: profile id,
    /// name, protocol, idle time, connected_at timestamp, and the running
    /// request counter. Agents can use this to plan cache-friendly call
    /// orderings and decide when to issue `aeroftp_close_connection`.
    pub async fn status(&self) -> Vec<serde_json::Value> {
        let conns = self.connections.lock().await;
        let mut result = Vec::new();
        let now_ms = now_ms();
        for (id, entry) in conns.iter() {
            let last_ms = entry.last_used_ms.load(Ordering::Relaxed);
            let idle_secs = now_ms.saturating_sub(last_ms) / 1000;
            let requests_served = entry.requests_served.load(Ordering::Relaxed);
            let in_use = Arc::strong_count(&entry.provider) > 1;
            let state = if in_use { "busy" } else { "idle" };
            result.push(serde_json::json!({
                "profile_id": id,
                "name": entry.profile_name,
                "protocol": entry.protocol,
                "state": state,
                "idle_secs": idle_secs,
                "connected_at": entry.connected_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "requests_served": requests_served,
                "crypt_notice": entry.crypt_notice,
            }));
        }
        result
    }
}

/// Pick the LRU entry that is not currently in use.
fn pick_lru_victim(conns: &HashMap<String, PooledConnection>) -> Option<String> {
    conns
        .iter()
        .filter(|(_, entry)| Arc::strong_count(&entry.provider) == 1)
        .min_by_key(|(_, entry)| entry.last_used_ms.load(Ordering::Relaxed))
        .map(|(id, _)| id.clone())
}

/// Drop a removed pool entry with an awaited disconnect. Must be called
/// OUTSIDE `self.connections.lock()`: the provider's `.disconnect().await`
/// can take seconds on stalled networks.
async fn disconnect_outside_lock(entry: PooledConnection) {
    // Arc::try_unwrap lets us get sole ownership of the provider when no
    // caller is still using it. If someone is (strong_count > 1), just drop
    // our reference and let the last holder clean up naturally.
    match Arc::try_unwrap(entry.provider) {
        Ok(mutex) => {
            let mut provider = mutex.into_inner();
            let _ = provider.disconnect().await;
        }
        Err(_arc) => {
            // Another caller still holds it; they own the disconnect lifecycle.
        }
    }
}

pub(crate) fn find_unique_profile<'a>(
    profiles: &'a [serde_json::Value],
    server_query: &str,
) -> Result<&'a serde_json::Value, String> {
    // An exact id, then an exact name: the order every surface shares, so
    // the CLI agent runs a change on the profile its approval was bound to.
    if let Some(index) =
        crate::ai_core::credential_provider::exact_profile_index(profiles, server_query, |p| {
            (
                p.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                p.get("name").and_then(|v| v.as_str()).unwrap_or(""),
            )
        })
    {
        return Ok(&profiles[index]);
    }
    let query_lower = server_query.to_lowercase();

    let matches: Vec<&serde_json::Value> = profiles
        .iter()
        .filter(|p| {
            p.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase()
                .contains(&query_lower)
        })
        .collect();

    match matches.as_slice() {
        [single] => Ok(*single),
        [] => Err(format!(
            "Server '{}' not found in saved profiles",
            server_query
        )),
        many => {
            let names = many
                .iter()
                .filter_map(|p| p.get("name").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "Server '{}' is ambiguous. Use an exact profile name or ID. Matches: {}",
                server_query, names
            ))
        }
    }
}

/// Crypt-overlay binding + unlock secrets resolved from a saved profile:
/// (unlock params, password, salt, Tier 1 keyfile digest).
pub type OverlaySecrets = (
    crate::crypt_compare::OverlayUnlockParams,
    String,
    String,
    Option<[u8; 32]>,
);

/// Resolve a server query to its crypt-overlay binding and unlock secrets, when
/// the saved profile has an enabled overlay. Returns `Ok(None)` for a profile
/// without one. The caller feeds the result into
/// `crate::crypt_compare::unlock_overlay_keys` so MCP `check_tree` decrypts the
/// remote tree the same way the GUI and CLI Compare do (Ehud, discussion #364).
///
/// The last tuple element is the Tier 1 keyfile digest, resolved fail-closed
/// from the profile's stored keyfile path (or `AEROFTP_CRYPT_OVERLAY_KEYFILE`):
/// a stored-but-unreadable keyfile refuses the operation.
///
/// A profile WITH an overlay but no stored password is an error (fail closed):
/// silently comparing ciphertext is the bug this closes. Exception: an
/// AeroCrypt vault with a keyfile may legally have an EMPTY password
/// (keyfile-only vault), so a missing password with a resolved keyfile digest
/// unlocks with `""` instead of erroring.
///
/// The anchor is the profile's own (`profile_overlay_scope`): its
/// `remoteScope`, else its start folder, read by the rule the connect reads
/// the start folder with. The pool's connect and `check_tree` both use it, as
/// the GUI and the CLI do; a binding without a folder was read as the whole
/// remote here, which encrypted the start folder's own name.
/// [`resolve_overlay_secrets`] for a connection built under the account
/// `captured` (the factory's capture): the profile, its binding and every
/// secret of the overlay are read from that account's partition
/// ([`resolve_overlay_secrets_in`]), never from the account active at the
/// moment of the read, so an account switch while the connection was built
/// or during the read (A to B and back included) cannot hand another
/// account's binding, or none, to this account's remote.
#[cfg(test)]
fn overlay_secrets_under(
    server_query: &str,
    captured: Option<i64>,
) -> Result<Option<OverlaySecrets>, String> {
    let store = CredentialStore::from_cache().ok_or_else(super::vault_unavailable)?;
    resolve_overlay_secrets_in(&store, captured, server_query, None)
}

/// `overlay_secrets_under` for the connection the pool admitted: the
/// binding of the profile it reads (the one the unlock parameters are built
/// from, no other read follows) must be `admitted`, the binding the
/// destination digest of the admission carried. A moved scope, name
/// encryption, kind or enabled flag refuses the connection here, before any
/// unlock, marker or write (review on #1712, round 2, thread 4905323486).
fn overlay_secrets_admitted(
    server_query: &str,
    captured: Option<i64>,
    admitted: &serde_json::Value,
) -> Result<Option<OverlaySecrets>, String> {
    let store = CredentialStore::from_cache().ok_or_else(super::vault_unavailable)?;
    resolve_overlay_secrets_in(&store, captured, server_query, Some(admitted))
}

/// [`resolve_overlay_secrets_in`] under the account active now, captured
/// once before any read.
pub fn resolve_overlay_secrets(server_query: &str) -> Result<Option<OverlaySecrets>, String> {
    let store = CredentialStore::from_cache().ok_or_else(super::vault_unavailable)?;
    let account = crate::user_partitions::cli_get_active_user(&store)?.map(|user| user.id);
    resolve_overlay_secrets_in(&store, account, server_query, None)
}

/// One overlay secret read, as the readers above give it: a read that
/// failed because the account changed since the list was read
/// ([`crate::user_partitions::ACCOUNT_CHANGED`]) stops the connection with
/// that error, never reads as "no secret" (review on #1712, comment
/// 4893376525: a swallowed account change let a keyfile-only attempt
/// continue with an empty password and another scope's keyfile digest).
/// Any other read failure keeps the old meaning, no stored secret.
fn overlay_secret(
    read: Result<Option<zeroize::Zeroizing<String>>, String>,
) -> Result<Option<String>, String> {
    match read {
        Ok(secret) => Ok(secret.map(|s| s.to_string())),
        Err(error) if error.starts_with(crate::user_partitions::ACCOUNT_CHANGED) => Err(error),
        Err(_) => Ok(None),
    }
}

/// The overlay of the profile `server_query` names in the list of
/// `account`, with its secrets read from that account only (owner-aware, as
/// the factory reads the server password). `None` is a connection that began
/// with no account: the legacy list and keys, refused once an account
/// exists.
fn resolve_overlay_secrets_in(
    store: &CredentialStore,
    account: Option<i64>,
    server_query: &str,
    admitted: Option<&serde_json::Value>,
) -> Result<Option<OverlaySecrets>, String> {
    let profiles = match account {
        Some(id) => crate::user_partitions::mcp_list_server_profiles(store, Some(id))?,
        None => {
            if crate::user_partitions::cli_get_active_user(store)?.is_some() {
                return Err(crate::user_partitions::ACCOUNT_CHANGED.to_string());
            }
            #[cfg(test)]
            tests::after_the_legacy_account_check();
            // The legacy list itself (review on #1712): a list read for "no
            // account" follows an account activated since the check above,
            // whose profile of the same id may carry no overlay and hand out
            // the raw provider. The check is repeated after the read, before
            // any answer, so an activation in between refuses the call.
            let profiles = crate::user_partitions::read_legacy_server_profiles_blob(store)?;
            #[cfg(test)]
            tests::after_the_legacy_list_read();
            if crate::user_partitions::cli_get_active_user(store)?.is_some() {
                return Err(crate::user_partitions::ACCOUNT_CHANGED.to_string());
            }
            profiles
        }
    };
    let read_secret = |key: &str| match account {
        Some(id) => crate::user_partitions::resolve_credential_for_user_owner_aware(store, id, key),
        None => crate::user_partitions::resolve_legacy_only_credential_checked(store, key),
    };
    let profile = find_unique_profile(&profiles, server_query)?;

    // Persistence is not part of this comparison. The probe's answer
    // (`jianguoyunDavFolder`) is the only thing a connect settles that a
    // failed save leaves out of the saved profile, and it cannot move an
    // overlay binding: a profile with an enabled overlay is never probed
    // (`profile_needs_jianguoyun_dav_probe` passes the overlay as "keep
    // written"), and `keeps_written_start` is true for it whatever the answer
    // says, so its start folder and its scope fallback read the same with or
    // without the field. A store that cannot be written therefore never
    // refuses here; only an overlay that really moved does (CR13 round 3,
    // decision 3).
    // The binding of THIS read, the one every parameter below is built from,
    // against the one the connection was admitted with: enabled, kind,
    // scope (the start-folder fallback included), name and header options.
    if let Some(admitted) = admitted {
        if crate::ai_core::credential_provider::overlay_binding(profile) != *admitted {
            return Err(
                "The crypt overlay of the saved server changed while the connection was made; nothing was written. Run the call again."
                    .to_string(),
            );
        }
    }

    let enabled = profile
        .get("aeroCryptOverlay")
        .and_then(|ov| ov.get("enabled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !enabled {
        return Ok(None);
    }

    let overlay = profile
        .get("aeroCryptOverlay")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let id = profile.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let kind = crate::crypt_overlay_provider::overlay_kind(&overlay).to_string();
    let remote_scope = crate::crypt_overlay_provider::profile_overlay_scope(profile);
    let filename_encryption = overlay
        .get("filenameEncryption")
        .and_then(|v| v.as_str())
        .unwrap_or("standard")
        .to_string();
    let directory_name_encryption = overlay
        .get("directoryNameEncryption")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    // Tier 1 keyfile second factor: resolve the stored keyfile path to its
    // digest BEFORE the password guard, fail-closed on an unreadable keyfile.
    let keyfile_digest =
        crate::crypt_overlay_provider::resolve_profile_keyfile_digest_for(store, account, id)?;
    let stored_password = overlay_secret(read_secret(&format!("aerocrypt_overlay_pw_{}", id)))?
        .filter(|s| !s.is_empty());
    // A secret from the environment carries no recorded form.
    let password_from_env = stored_password.is_none();
    let password = stored_password
        .or_else(|| std::env::var("AEROFTP_CRYPT_OVERLAY_PASSWORD").ok())
        // Set but empty is no password: never rclone's all-zero key.
        .filter(|s| !s.is_empty());
    // A keyfile-only AeroCrypt vault legally has an empty password; keyfiles do
    // not apply to rclone-crypt, which keeps requiring a password.
    let password = match password {
        Some(p) => p,
        None if kind == "aerocrypt" && keyfile_digest.is_some() => String::new(),
        None => return Err(
            "Crypt overlay profile has no stored password. Store it in the AeroFTP GUI, or set AEROFTP_CRYPT_OVERLAY_PASSWORD."
                .to_string(),
        ),
    };
    let stored_salt = overlay_secret(read_secret(&format!("aerocrypt_overlay_salt_{}", id)))?;
    let salt_from_env = stored_salt.is_none();
    let salt = stored_salt
        .or_else(|| std::env::var("AEROFTP_CRYPT_OVERLAY_SALT").ok())
        .unwrap_or_default();
    let (password_form, salt_form) = crate::rclone_crypt::crypt_secret_forms(profile);
    let local_config_json =
        overlay_secret(read_secret(&format!("aerocrypt_overlay_config_{}", id)))?
            .filter(|s| !s.is_empty());

    let with_header = overlay
        .get("withHeader")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let params = crate::crypt_compare::OverlayUnlockParams {
        kind,
        remote_scope,
        filename_encryption,
        directory_name_encryption,
        off_suffix: None,
        profile_id: Some(id.to_string()),
        local_config_json,
        local_config_salt: if salt.is_empty() {
            None
        } else {
            Some(salt.clone())
        },
        with_header,
        use_default_salt: crate::crypt_overlay_provider::overlay_uses_default_salt(&overlay),
        password_form: crate::rclone_crypt::secret_form_for_source(
            password_form,
            password_from_env,
            "AEROFTP_CRYPT_OVERLAY_PASSWORD_FORM",
        ),
        salt_form: crate::rclone_crypt::secret_form_for_source(
            salt_form,
            salt_from_env,
            "AEROFTP_CRYPT_OVERLAY_SALT_FORM",
        ),
    };
    Ok(Some((params, password, salt, keyfile_digest)))
}

/// Resolve a server query (name, ID, or unique substring) to a profile ID.
/// The profile `server_query` names, as its id, connection identity and the
/// start folder it names now (before any connect settles it).
fn resolve_profile_target(server_query: &str) -> Result<(String, Option<String>, String), String> {
    let store = CredentialStore::from_cache().ok_or_else(super::vault_unavailable)?;
    // MUV-5: the active user's profiles (env-passphrase unlock supported).
    let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store)?;
    let matched = find_unique_profile(&profiles, server_query)?;
    let id = matched
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or(server_query)
        .to_string();
    Ok((id, profile_identity(matched), profile_initial_path(matched)))
}

/// The start folder a saved profile opens, read as the GUI and the CLI read
/// it, by the rule its overlay anchor is read with
/// (`profile_loader::profile_start_folder`).
fn profile_initial_path(profile: &serde_json::Value) -> String {
    crate::profile_loader::profile_start_folder(profile)
}

/// Map a saved profile's protocol string to its provider type. Extracted from
/// `create_provider_from_vault` so the mapping is testable: the resources
/// surface announces capabilities per provider, and an arm missing here makes
/// an announced provider unbuildable (MI-02: Immich, ImageKit, Uploadcare,
/// Cloudinary and native B2 were announced and unreachable). Matching ignores
/// case and common separators used in manually entered profile protocols.
fn protocol_to_provider_type(protocol: &str) -> Option<ProviderType> {
    ProviderType::from_lowercase(protocol)
}

fn refuse_relaxed_vault_profile(profile: &serde_json::Value, strict: bool) -> Result<(), String> {
    match crate::profile_security::strict_profile_refusal_when(strict, profile) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

fn credential_after_strict_check<T>(
    profile: &serde_json::Value,
    strict: bool,
    read: impl FnOnce() -> T,
) -> Result<T, String> {
    refuse_relaxed_vault_profile(profile, strict)?;
    Ok(read())
}

/// Create a StorageProvider from vault credentials. Supports all non-OAuth2 protocols
/// plus OAuth2 providers when valid tokens exist in the vault.
///
/// Returns the provider, the profile name, the profile's protocol label
/// (upper-case), the auth deadline, the matched profile (with the Jianguoyun
/// `dav` answer applied when the probe ran), the captured user id and the
/// probe's answer, so the pool builds the provider on the settled start
/// folder (`jianguoyun_dav_folder::settle_before_connect`).
#[cfg(test)]
pub(crate) async fn create_provider_from_vault(
    server_query: &str,
    identity: Option<&str>,
    approved: Option<&str>,
) -> Result<
    (
        Box<dyn StorageProvider>,
        String,
        String,
        Option<i64>,
        serde_json::Value,
        Option<i64>,
        Option<bool>,
        VaultTarget,
    ),
    String,
> {
    create_provider_from_vault_with_reader(
        server_query,
        identity,
        approved,
        None,
        crate::user_partitions::mcp_list_server_profiles,
        crate::profile_security::strict_profiles_enabled(),
        vault_profile_password,
        None,
    )
    .await
}

async fn create_provider_from_vault_with_secrets(
    server_query: &str,
    identity: Option<&str>,
    approved: Option<&str>,
    connect_secrets: &mut Option<Vec<String>>,
) -> Result<
    (
        Box<dyn StorageProvider>,
        String,
        String,
        Option<i64>,
        serde_json::Value,
        Option<i64>,
        Option<bool>,
        VaultTarget,
    ),
    String,
> {
    create_provider_from_vault_with_reader(
        server_query,
        identity,
        approved,
        None,
        crate::user_partitions::mcp_list_server_profiles,
        crate::profile_security::strict_profiles_enabled(),
        vault_profile_password,
        Some(connect_secrets),
    )
    .await
}

/// The secrets of a connection that failed: those read `before` it, and the ones the
/// vault has `now`, because the connection itself can have renewed its token. `None`
/// when either could not be read.
pub(crate) fn with_renewed_secrets(
    before: Option<Vec<String>>,
    now: Result<Vec<String>, String>,
) -> Option<Vec<String>> {
    let mut secrets = before?;
    secrets.extend(now.ok()?);
    Some(secrets)
}

/// Connects once and keeps the config's known secrets out of the error text, which
/// is not shown when they could not be read (`None`).
async fn connect_or_scrubbed_error(
    connect: impl std::future::Future<Output = Result<(), crate::providers::ProviderError>>,
    secrets: Option<&[String]>,
    server_query: &str,
) -> Result<(), String> {
    connect.await.map_err(|e| {
        let error = e.to_string();
        let clean = match secrets {
            Some(secrets) => crate::providers::sanitize_connect_error(&error, secrets),
            None => crate::providers::redact_connection_secrets(&error, None),
        };
        format!("Connection to '{}' failed: {}", server_query, clean)
    })
}

/// [`create_provider_from_vault`] under `account`, captured by the caller
/// before it read the profile (`user_partitions::LEGACY_ONLY_ACCOUNT` for a
/// caller that began with no account): an account switch since then does
/// not move the profile read, the credentials or the probe's record to the
/// account now active.
pub(crate) async fn create_provider_from_vault_for_account(
    server_query: &str,
    account: i64,
) -> Result<
    (
        Box<dyn StorageProvider>,
        String,
        String,
        Option<i64>,
        serde_json::Value,
        Option<i64>,
        Option<bool>,
        VaultTarget,
    ),
    String,
> {
    create_provider_from_vault_with_reader(
        server_query,
        None,
        None,
        Some(account),
        crate::user_partitions::mcp_list_server_profiles,
        crate::profile_security::strict_profiles_enabled(),
        vault_profile_password,
        None,
    )
    .await
}

/// The production password reader for [`create_provider_from_vault`]. A
/// captured account reads its own partition only, with the same owner-aware
/// legacy fallback the session-token path below uses, so a secondary account
/// never receives the legacy owner's shared `server_<id>` row. A captured
/// `None` reads the legacy keys only and fails closed when an account has
/// appeared by the time of the read: the read must never follow a switch to
/// another account.
fn vault_profile_password(
    store: &CredentialStore,
    user_id: Option<i64>,
    key: &str,
) -> Result<String, String> {
    let resolved = match user_id {
        Some(uid) => {
            crate::user_partitions::resolve_credential_for_user_owner_aware(store, uid, key)
        }
        None => crate::user_partitions::resolve_legacy_only_credential_checked(store, key),
    };
    Ok(resolved?.map(|s| s.to_string()).unwrap_or_default())
}

#[allow(clippy::too_many_arguments)]
async fn create_provider_from_vault_with_reader(
    server_query: &str,
    identity: Option<&str>,
    approved: Option<&str>,
    captured: Option<i64>,
    read_profiles: impl Fn(&CredentialStore, Option<i64>) -> Result<Vec<serde_json::Value>, String>,
    strict: bool,
    read_credential: impl FnOnce(&CredentialStore, Option<i64>, &str) -> Result<String, String>,
    mut connect_secrets: Option<&mut Option<Vec<String>>>,
) -> Result<
    (
        Box<dyn StorageProvider>,
        String,
        String,
        Option<i64>,
        serde_json::Value,
        Option<i64>,
        Option<bool>,
        VaultTarget,
    ),
    String,
> {
    let store = CredentialStore::from_cache().ok_or_else(super::vault_unavailable)?;
    // MUV-5: capture the active user id ONCE before reading anything, so the
    // profile list, the password and the session token all come from the same
    // user partition even if the active account switches while this connect
    // runs (the GUI can switch on another thread at any point). The transient
    // env-passphrase unlock done inside `mcp_list_server_profiles` also primes
    // the session so the per-user `server_<id>` row decrypts.
    // A caller that captured the account itself passes it (`captured`).
    let user_id = match captured {
        Some(account) => Some(account),
        None => crate::user_partitions::cli_get_active_user(&store)?.map(|user| user.id),
    };
    let profiles = read_profiles(&store, user_id)?;

    let matched = find_unique_profile(&profiles, server_query)?;
    // The profile read again here is the one opened: it must still connect
    // where it did when the pool checked it.
    approved_target_unchanged(server_query, identity, profile_identity(matched).as_deref())?;

    let profile_id = matched.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let profile_name = matched
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("unnamed");
    let protocol = matched
        .get("protocol")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let host = matched.get("host").and_then(|v| v.as_str()).unwrap_or("");
    let port = matched.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    let username = matched
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let initial_path = profile_initial_path(matched);
    let initial_path = initial_path.as_str();

    // Load the credential blob. The GUI stores either a raw password string or a
    // JSON object with {username, password, access_token, ...}. The S3 bucket
    // and provider-specific options live in the profile's `options` field, not
    // in the credential blob.
    // MUV-5: per-user store of the account captured above, owner-aware like the
    // session-token path below (the legacy vault answers only its owner). A
    // captured `None` reads the legacy keys only and fails closed if an account
    // appeared since the capture.
    // Strict mode holds here too: the read is never attempted for a relaxed
    // saved profile when strict mode is active. The password reads through the
    // user captured above, so it always comes from the same partition as the
    // profile list and the session token below.
    let raw_cred = credential_after_strict_check(matched, strict, || {
        read_credential(&store, user_id, &format!("server_{}", profile_id))
    })
    .and_then(|inner| inner)?;

    let (mut resolved_username, mut password) = parse_server_credential(&raw_cred, username);

    // Filen Desktop local bridges default to admin/admin unless the user changed
    // them; the GUI applies that fallback at connect time but the saved profile
    // stays blank, so the MCP pool must apply parity here (#368). Shared with the
    // CLI via profile_loader to prevent drift. Explicit values win. Runs before
    // the OAuth-token emptiness check below (bridges are WebDAV/S3, not OAuth).
    apply_local_bridge_credential_defaults(
        matched.get("providerId").and_then(|v| v.as_str()),
        &mut resolved_username,
        &mut password,
    );

    let username: &str = &resolved_username;

    let provider_type = match protocol_to_provider_type(protocol) {
        Some(pt) => pt,
        None => {
            return Err(format!(
                "Protocol '{}' on server '{}' is not yet supported via MCP. \
                 Supported: FTP, FTPS, SFTP, WebDAV, S3, GitHub, GitLab, MEGA, Azure, \
                 Filen, Internxt, kDrive, Jottacloud, DrimeCloud, FileLu, Koofr, \
                 OpenDrive, YandexDisk, Swift, Immich, Twake Drive, ImageKit, Uploadcare, \
                 Cloudinary, Backblaze B2, Dosya. OAuth2 providers (Google Drive, Dropbox, \
                 OneDrive, Box, pCloud, Zoho) require valid tokens in vault.",
                protocol, profile_name
            ));
        }
    };

    let scope = crate::profile_auth::AuthScope {
        store: &store,
        user_id,
    };
    if let Some(provider) = crate::profile_auth::provider_for_profile(&scope, matched).await? {
        if let Some(slot) = connect_secrets.as_deref_mut() {
            let secrets = crate::profile_auth::saved_sign_in_secrets(&scope, matched);
            *slot = secrets.ok().map(|mut secrets| {
                secrets.push(password);
                secrets
            });
        }
        let deadline = crate::profile_auth::connection_deadline(&scope, matched)?;
        return Ok((
            provider,
            profile_name.to_string(),
            protocol.to_uppercase(),
            deadline,
            matched.clone(),
            user_id,
            None,
            profile_auth_target(matched, username),
        ));
    }

    // For OAuth2 providers, check that we have a valid token
    if (provider_type.requires_oauth2() || matches!(provider_type, ProviderType::FourShared))
        && password.is_empty()
    {
        return Err(format!(
            "OAuth2 provider '{}' on server '{}' has no usable access token in \
             the vault. Re-authenticate this provider in the AeroFTP desktop \
             app: the MCP server reloads the refreshed token from the vault \
             automatically on the next call (no manual retry loop, no server \
             restart needed). If it still fails after re-auth, the stored \
             refresh token itself is revoked or expired.",
            protocol, profile_name
        ));
    }

    // Provider options from the profile (bucket, region, endpoint, etc.): the
    // vault credential alone does not carry them, they live in
    // `profile.options`, with the per-protocol defaults applied on top.
    let (mut extra, resolved_host) = profile_connection_extra(matched, provider_type, host);
    let requires_stored_session_token = matched
        .get("hasStoredSessionToken")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    crate::profile_loader::inject_vault_s3_session_token(
        provider_type,
        Some(profile_id),
        requires_stored_session_token,
        &mut extra,
        |key| {
            // The token must come from the SAME captured account as the
            // password read above: a captured None is checked legacy-only and
            // fails closed if an account became active between the two reads.
            crate::profile_loader::resolve_vault_s3_session_token_captured(&store, user_id, key)
        },
    )?;

    let mut config = ProviderConfig {
        name: profile_name.to_string(),
        provider_type,
        host: resolved_host,
        port: if port > 0 { Some(port) } else { None },
        username: if username.is_empty() {
            None
        } else {
            Some(username.to_string())
        },
        password: if password.is_empty() {
            None
        } else {
            Some(password)
        },
        initial_path: Some(initial_path.to_string()),
        extra,
    };

    // Jianguoyun `dav` probe, before the real provider exists: a short-lived
    // connection at the account root asks the server whether a real top-level
    // `dav` folder exists, records a certain answer in the saved profile and
    // applies it to this in-memory copy. The real provider is then built on
    // the settled start folder, so its `server_root` opens where the files
    // are; a `cd` after connect could never move that root (T1/T8).
    let mut settled_profile = matched.clone();
    let mut reconciled = false;
    let settled = crate::jianguoyun_dav_folder::settle_before_connect(
        &config,
        &store,
        user_id,
        &mut settled_profile,
    )
    .await;
    if settled.probed {
        // The probe can take seconds: the saved profile is read again under
        // the same account, and a connection whose profile was removed or
        // moved to another target meanwhile is refused, whatever the probe
        // answered, instead of opening the target the profile no longer
        // names.
        let current = read_profiles(&store, user_id)?;
        let fresh = current
            .iter()
            .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(profile_id));
        // The provider is built from `matched`: its connection settings,
        // not only its target, must still be the saved ones (review on
        // #1712: a certificate check turned on during the probe).
        let still_there =
            fresh.is_some_and(|p| crate::jianguoyun_dav_folder::same_connection(p, matched));
        if settled.moved || !still_there {
            return Err(format!(
                "The saved profile '{profile_name}' changed while connecting; nothing was done. Run the call again."
            ));
        }
        // Another connection may have saved a newer Jianguoyun answer while
        // this call's probe ran (and came back uncertain, keeping the old
        // clone). Reconcile the clone with that newer saved answer before
        // the start folder and the approval check read it, so an approval
        // for the old folder is refused instead of opening the account
        // root the saved profile no longer names. With no newer answer
        // (generation not greater) the settled clone stands as it was.
        // The answer handed back follows the same winning decision as the
        // folder (review on #1712): the GUI gives it precedence over the
        // saved field.
        if let Some(fresh_profile) = fresh {
            let fresh_generation = fresh_profile
                .get(crate::jianguoyun_dav_folder::GENERATION)
                .and_then(serde_json::Value::as_u64);
            let settled_generation = settled_profile
                .get(crate::jianguoyun_dav_folder::GENERATION)
                .and_then(serde_json::Value::as_u64);
            if fresh_generation.is_some_and(|fresh_gen| fresh_gen > settled_generation.unwrap_or(0))
            {
                reconciled = true;
                if let Some(object) = settled_profile.as_object_mut() {
                    match fresh_profile.get(crate::jianguoyun_dav_folder::FIELD) {
                        Some(answer) => {
                            object.insert(
                                crate::jianguoyun_dav_folder::FIELD.to_string(),
                                answer.clone(),
                            );
                        }
                        None => {
                            object.remove(crate::jianguoyun_dav_folder::FIELD);
                        }
                    }
                    match fresh_profile.get(crate::jianguoyun_dav_folder::GENERATION) {
                        Some(generation) => {
                            object.insert(
                                crate::jianguoyun_dav_folder::GENERATION.to_string(),
                                generation.clone(),
                            );
                        }
                        None => {
                            object.remove(crate::jianguoyun_dav_folder::GENERATION);
                        }
                    }
                }
            }
        }
    }
    if settled.probed || settled.ignored_foreign_answer {
        config.initial_path = Some(profile_initial_path(&settled_profile));
        // The answer can move the start folder an approval saw (its
        // identity names it): a call approved for one folder is refused
        // here, before any provider exists. A call nobody approved
        // (`approved` None, a read) goes on at the settled folder;
        // `identity`, the pool's own lookup, only guards an edit between the
        // two profile reads above.
        if let Err(refused) = approved_target_unchanged(
            server_query,
            approved,
            profile_identity(&settled_profile).as_deref(),
        ) {
            // A recorded answer lets the next approval name the folder the
            // connection opens; one that is not saved does not, and a new
            // approval would be refused again. The reread above may have
            // adopted a newer saved answer (`reconciled`): that decision is
            // the saved winner, so the unsaved diagnostic does not belong to
            // it.
            return Err(match (&settled.unsaved, reconciled) {
                (Some(reason), false) => format!(
                    "{refused} The server's answer that moves the start folder is not saved ({reason}): make the profile store writable again, then approve the call again."
                ),
                _ => refused,
            });
        }
    }

    // Where the provider lands, from the very config it is built with.
    let destinations =
        crate::ai_core::credential_provider::connection_destinations(&settled_profile, &config);
    if let Some(slot) = connect_secrets {
        *slot = Some(crate::providers::config_secret_values(&config));
    }
    let provider = ProviderFactory::create(&config)
        .map_err(|e| format!("Failed to create provider for '{}': {}", profile_name, e))?;
    let reconciled_answer =
        reconciled.then(|| crate::jianguoyun_dav_folder::stored_answer(&settled_profile));

    Ok((
        provider,
        profile_name.to_string(),
        protocol.to_uppercase(),
        None,
        settled_profile,
        user_id,
        // The GUI otherwise falls back to the stored field. A foreign
        // positive answer must select the account root for this connect
        // without ever writing an "absent" observation to the profile.
        if settled.ignored_foreign_answer {
            Some(false)
        } else if let Some(answer) = reconciled_answer {
            answer
        } else {
            settled.answer
        },
        // The user the credential resolved to, as the provider logs in, and
        // where it lands.
        VaultTarget {
            login: VaultLogin((!username.is_empty()).then(|| username.to_string())),
            destination: destinations.directory,
            literal_destination: destinations.literal,
            overlay: destinations.overlay,
        },
    ))
}

/// The [`VaultTarget`] of a provider `profile_auth` built for `profile`: no
/// `ProviderConfig` exists on that path, so the destination is the options
/// digest, bound to the overlay exactly as the factory path binds it (a
/// scope moved between a preview and a new connection must not pass here
/// either; review on #1712, round 2, thread 4905323486).
fn profile_auth_target(profile: &serde_json::Value, username: &str) -> VaultTarget {
    use crate::ai_core::credential_provider::{bind_overlay, overlay_binding, profile_destination};
    let overlay = overlay_binding(profile);
    let destination = bind_overlay(profile_destination(profile), &overlay);
    VaultTarget {
        login: VaultLogin((!username.is_empty()).then(|| username.to_string())),
        literal_destination: destination.clone(),
        destination,
        overlay,
    }
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn a_fake_failed_connect_does_not_repeat_the_password() {
        let secrets = vec!["fixture-pw-9911".to_string()];
        let message = connect_or_scrubbed_error(
            async {
                Err::<(), _>(crate::providers::ProviderError::ConnectionFailed(
                    "421 go away fixture-pw-9911".to_string(),
                ))
            },
            Some(&secrets),
            "lab",
        )
        .await
        .expect_err("the fake connect fails");
        assert!(message.contains("Connection to 'lab' failed"), "{message}");
        assert!(message.contains("421 go away [REDACTED]"), "{message}");
        assert!(!message.contains("fixture-pw-9911"), "{message}");
    }

    /// Requested 321: a client reads what to do about a plain-HTTP refusal, the
    /// safe way first, whatever the length of the profile's name. Only the
    /// error itself is cut at 200 characters.
    #[tokio::test]
    async fn a_plain_http_refusal_says_what_to_do_within_the_cut() {
        use crate::providers::{ProviderConfig, ProviderType};
        let name = "a long profile name ".repeat(15);
        for (kind, host) in [
            (ProviderType::Swift, "http://keystone.example.com:5000/v2.0"),
            (ProviderType::S3, "http://minio.storage.example.com:9000"),
        ] {
            let mut provider = ProviderFactory::create(&ProviderConfig {
                name: name.clone(),
                provider_type: kind,
                host: host.to_string(),
                port: None,
                username: Some("user".to_string()),
                password: Some("fixture-pw-321".to_string()),
                initial_path: None,
                extra: HashMap::from([("bucket".to_string(), "b".to_string())]),
            })
            .expect("provider");
            let message = connect_or_scrubbed_error(provider.connect(), Some(&[]), &name)
                .await
                .expect_err("nobody accepted plain HTTP");
            assert!(message.ends_with("..."), "the error was cut: {message}");
            let safe = message.find("https://").expect("the safe way");
            let accept = message
                .find("`aeroftp-cli profile-accept-cleartext`")
                .expect("the command");
            assert!(safe < accept, "{message}");
            assert!(message.contains("connection form"), "{message}");
        }
    }

    /// CodeRabbit on #1794: Google Drive renews an expired token inside `connect`, and
    /// the server can repeat the new one, which nobody had read.
    #[tokio::test]
    async fn a_failed_connect_does_not_repeat_the_token_it_renewed() {
        let (old, new) = ("opaqueaccess77", "opaquerenewed88");
        let said = |secrets: Option<Vec<String>>| async move {
            let failed = crate::providers::ProviderError::ConnectionFailed(format!(
                "500 after {old} came {new}"
            ));
            connect_or_scrubbed_error(async { Err::<(), _>(failed) }, secrets.as_deref(), "lab")
                .await
                .expect_err("the fake connect fails")
        };
        let before = || Some(vec![old.to_string()]);
        let message = said(with_renewed_secrets(before(), Ok(vec![new.to_string()]))).await;
        assert!(
            message.contains("500 after [REDACTED] came [REDACTED]"),
            "{message}"
        );
        for unread in [
            with_renewed_secrets(before(), Err("locked".to_string())),
            with_renewed_secrets(None, Ok(vec![new.to_string()])),
        ] {
            let message = said(unread).await;
            assert!(message.contains("could not be read again"), "{message}");
            assert!(!message.contains("opaque"), "{message}");
        }
    }

    /// The saved sign-in is read a second time for the scrub: when that read fails,
    /// the text of the server could hold it and is not shown.
    #[tokio::test]
    async fn a_failed_connect_says_nothing_of_the_server_when_its_secrets_are_not_known() {
        for (error, refused) in [
            ("[401] opaqueaccess77", true),
            ("421 opaqueaccess77", false),
        ] {
            let failed = crate::providers::ProviderError::ConnectionFailed(error.to_string());
            let message = connect_or_scrubbed_error(async { Err::<(), _>(failed) }, None, "lab")
                .await
                .expect_err("the fake connect fails");
            assert!(message.contains("Connection to 'lab' failed"), "{message}");
            assert!(message.contains("could not be read again"), "{message}");
            assert!(!message.contains("opaqueaccess77"), "{message}");
            assert_eq!(crate::ai::sign_in_refused(&message), refused, "{message}");
        }
    }

    /// Greptile on #1524: `agent --mcp --strict` connected saved profiles that
    /// turn a security check off. The full vault path refuses them before any
    /// credential is read; non-strict mode keeps its existing behavior.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_vault_connect_path_applies_strict_mode() {
        // Hermetic: no reads from the real config dir, no leaked env.
        let _env = crate::test_env::lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let env_dir = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", env_dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.db");
        let key = [0x24; 32];
        CredentialStore::write_test_vault(&path, &key);
        CredentialStore::cache_vault(path, key);
        struct ClearCache;
        impl Drop for ClearCache {
            fn drop(&mut self) {
                CredentialStore::clear_cache();
            }
        }
        let _clear = ClearCache;
        let profile = serde_json::json!({
            "id": "srv_relaxed", "name": "lab", "host": "files.example.com",
            "port": 22, "username": "user", "protocol": "sftp",
            "options": {"trustUnknownHosts": true}
        });

        let read = std::cell::Cell::new(false);
        let refused = create_provider_from_vault_with_reader(
            "lab",
            None,
            None,
            None,
            {
                let profile = profile.clone();
                move |_, _| Ok(vec![profile.clone()])
            },
            true,
            |_, _, key| {
                assert_eq!(key, "server_srv_relaxed");
                read.set(true);
                Ok("fixture-secret".to_string())
            },
            None,
        )
        .await
        .err()
        .expect("strict mode must refuse the relaxed profile");
        assert!(refused.contains("strict mode"), "{refused}");
        assert!(!read.get(), "strict refusal precedes credential resolution");

        let allowed = credential_after_strict_check(&profile, false, || {
            read.set(true);
            "fixture-secret".to_string()
        });
        assert_eq!(allowed.unwrap(), "fixture-secret");
        assert!(read.get());

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
    }

    /// The profile list and the password must come from the SAME account: the
    /// user id captured before the profile read is exactly the one the
    /// credential read receives, so an account switch mid-connect cannot mix
    /// one user's profile list with another user's password.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_vault_connect_path_reads_profiles_and_password_from_one_captured_user() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::the_vault_connect_path_reads_profiles_and_password_from_one_captured_user",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic pool user master").unwrap();
        CredentialStore::unlock_with_master("synthetic pool user master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let first = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        let second =
            crate::user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                .unwrap()
                .id;
        crate::user_partitions::set_active_user(&conn, first).unwrap();
        drop(conn);

        use std::cell::RefCell;
        let seen = RefCell::new(Vec::new());
        let profile = serde_json::json!({
            "id": "srv_pool", "name": "lab", "host": "files.example.com",
            "port": 22, "username": "user", "protocol": "sftp",
        });
        let result = create_provider_from_vault_with_reader(
            "lab",
            None,
            None,
            None,
            {
                let profile = profile.clone();
                let seen = &seen;
                move |_, user| {
                    seen.borrow_mut().push(format!("profiles:{user:?}"));
                    // Switch the active account to the second account INSIDE the
                    // profile read: the credential read after it must still use
                    // the account captured before this callback ran.
                    let conn = crate::user_partitions::open_or_init_cli().unwrap();
                    crate::user_partitions::set_active_user(&conn, second).unwrap();
                    drop(conn);
                    Ok(vec![profile.clone()])
                }
            },
            false,
            |_, user, key| {
                seen.borrow_mut().push(format!("cred:{user:?}:{key}"));
                Ok("fixture-secret".to_string())
            },
            None,
        )
        .await;
        let (_provider, name, proto, _deadline, ..) = result.expect("the pool connect must build");
        assert_eq!(name, "lab");
        assert_eq!(proto, "SFTP");
        assert_eq!(
            seen.borrow().as_slice(),
            [
                format!("profiles:{:?}", Some(first)),
                format!("cred:{:?}:server_srv_pool", Some(first)),
            ],
            "both reads must carry the user captured before the profile read"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// F9/R18 pins for the production password reader
    /// [`vault_profile_password`]: a captured account reads its own partition
    /// even after a switch (switch after owner capture, switch after profile
    /// selection, no-switch control), a secondary account never falls back to
    /// the legacy owner's shared vault row, and a captured `None` reads the
    /// legacy keys only and fails closed once an account has appeared.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_password_read_is_bound_to_the_captured_account_and_never_cross_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::the_password_read_is_bound_to_the_captured_account_and_never_cross_account",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic pool reader master").unwrap();
        CredentialStore::unlock_with_master("synthetic pool reader master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
        let first = crate::user_partitions::get_active_user(&conn)
            .unwrap()
            .expect("first account")
            .id;
        let root_key = store.derive_user_partition_wrapping_key();
        let second =
            crate::user_partitions::create_user(&mut conn, &root_key, "Second", None, None, None)
                .unwrap()
                .id;
        crate::user_partitions::set_active_user(&conn, first).unwrap();
        drop(conn);
        let switch_to_second = || {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            crate::user_partitions::set_active_user(&conn, second).unwrap();
        };

        // The first account is the legacy owner: its partition row and the
        // shared vault both answer for it. The second account has no row.
        crate::user_partitions::store_credential_for_user(
            &store,
            first,
            "server_srv_pool",
            "password",
            "pw-of-first",
        )
        .unwrap();
        store.store("server_shared", "legacy-owner-pw").unwrap();

        // No-switch control: captured first, active first.
        assert_eq!(
            vault_profile_password(&store, Some(first), "server_srv_pool").unwrap(),
            "pw-of-first"
        );

        // Switch after owner capture (before the profile read): the captured
        // id still drives the read, so the password stays the first
        // account's and is not an error.
        switch_to_second();
        assert_eq!(
            vault_profile_password(&store, Some(first), "server_srv_pool").unwrap(),
            "pw-of-first",
            "a switch after the capture must not move the password read"
        );

        // Switch after profile selection: same captured id at the credential
        // read, same answer.
        switch_to_second();
        assert_eq!(
            vault_profile_password(&store, Some(first), "server_srv_pool").unwrap(),
            "pw-of-first",
            "a switch after profile selection must not move the password read"
        );

        // R18: the secondary account has no partition row; the owner-aware
        // reader must NOT fall back to the legacy owner's shared vault row.
        assert_eq!(
            vault_profile_password(&store, Some(second), "server_shared").unwrap(),
            "",
            "a secondary account must not receive the legacy owner's shared credential"
        );
        // The legacy owner itself still gets the shared fallback.
        assert_eq!(
            vault_profile_password(&store, Some(first), "server_shared").unwrap(),
            "legacy-owner-pw"
        );

        // A captured None with an account now active fails closed.
        let err = vault_profile_password(&store, None, "server_shared").unwrap_err();
        assert!(
            err.contains(crate::user_partitions::ACCOUNT_CHANGED),
            "a captured None must fail closed once an account appeared: {err}"
        );

        // Captured None with no account at all reads the legacy keys only.
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute("DELETE FROM global_state WHERE key = 'active_user_id'", [])
                .unwrap();
        }
        assert_eq!(
            vault_profile_password(&store, None, "server_shared").unwrap(),
            "legacy-owner-pw",
            "with no account at capture the legacy keys are read"
        );
        // ...but the moment an account appears, the same None capture refuses.
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            crate::user_partitions::set_active_user(&conn, first).unwrap();
        }
        let err = vault_profile_password(&store, None, "server_shared").unwrap_err();
        assert!(
            err.contains(crate::user_partitions::ACCOUNT_CHANGED),
            "legacy-only read must refuse once an account is active: {err}"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }
    use super::*;

    /// F9 pin for the MCP token read: the S3 session token is resolved through
    /// the SAME captured account as the password. A connect that captured no
    /// account (legacy) and sees an account activate between the password read
    /// and the token read fails closed with ACCOUNT_CHANGED instead of serving
    /// the newly active account's token to a legacy caller.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_mcp_token_read_fails_closed_when_an_account_activates_between_password_and_token()
    {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::the_mcp_token_read_fails_closed_when_an_account_activates_between_password_and_token",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic pool token master").unwrap();
        CredentialStore::unlock_with_master("synthetic pool token master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        // The migrated CLI activates a default account; clear the active row
        // so the connect captures no account (legacy).
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute("DELETE FROM global_state WHERE key = 'active_user_id'", [])
                .unwrap();
        }
        assert!(
            crate::user_partitions::cli_get_active_user(&store)
                .unwrap()
                .is_none(),
            "cleared active row must give the legacy capture"
        );

        let profile = serde_json::json!({
            "id": "srv_sts_mcp", "name": "lab-s3", "host": "s3.example.com",
            "port": 443, "username": "", "protocol": "s3",
            "hasStoredSessionToken": true,
            "options": {"bucket": "bkt", "region": "eu-west-1"},
        });
        let result = create_provider_from_vault_with_reader(
            "lab-s3",
            None,
            None,
            None,
            {
                let profile = profile.clone();
                move |_, user| {
                    assert!(
                        user.is_none(),
                        "the profile read carries the legacy capture"
                    );
                    Ok(vec![profile.clone()])
                }
            },
            false,
            |store, _user, key| {
                assert_eq!(key, "server_srv_sts_mcp");
                // An account activates AFTER the capture, during the password
                // read and before the session-token read.
                let mut conn = crate::user_partitions::open_or_init_cli().unwrap();
                let root_key = store.derive_user_partition_wrapping_key();
                let first = crate::user_partitions::create_user(
                    &mut conn, &root_key, "First", None, None, None,
                )
                .unwrap()
                .id;
                crate::user_partitions::set_active_user(&conn, first).unwrap();
                drop(conn);
                Ok("fixture-secret".to_string())
            },
            None,
        )
        .await;
        let err = result
            .err()
            .expect("the token read must fail closed after the account activates");
        assert!(
            err.contains(crate::user_partitions::ACCOUNT_CHANGED),
            "expected ACCOUNT_CHANGED from the captured-None token read, got: {err}"
        );

        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
    }

    /// `invalidate` removes an inserted probe. No vault is opened and no
    /// server is dialed. `with_provider` is not driven here:
    /// `get_provider_expecting` reads the vault, and a retry would call
    /// `create_provider_from_vault`. The classification and the post-retry
    /// drop are pinned next to `pooled_session_action`.
    #[tokio::test]
    async fn invalidate_removes_an_inserted_probe() {
        use crate::providers::probe_fake::ProbeFake;
        use crate::providers::ProviderError;

        let pool = ConnectionPool::new(4, std::time::Duration::from_secs(300));
        let mut fake = ProbeFake::new();
        fake.list_error = Some(|| ProviderError::ConnectionLost("broken pipe".into()));
        let held = pool
            .insert_for_test("srv_probe", "probe", Box::new(fake))
            .await;
        let status = pool.status().await;
        assert_eq!(status.len(), 1);
        assert!(status[0]["crypt_notice"].is_null(), "{status:?}");
        let listed = held.lock().await.list("/").await.unwrap_err();
        assert!(listed.to_string().contains("Connection lost"), "{listed}");
        drop(held);
        assert_eq!(pool.invalidate("probe").await.as_deref(), Some("probe"));
        assert!(pool.status().await.is_empty());
    }

    /// A call approved while the profile connected to one host never opens
    /// another: the pool compares what the profile connects to now with what
    /// the approval saw, computed the same way on both sides.
    #[test]
    fn a_profile_edited_after_the_approval_is_refused() {
        let profile = serde_json::json!({"id": "srv_1", "name": "lab", "host": "a.example", "port": 21, "username": "u", "protocol": "ftp"});
        let approved = crate::ai_core::ServerProfile::from_profile_json(&profile)
            .unwrap()
            .connection_identity();
        assert_eq!(
            profile_identity(&profile).as_deref(),
            Some(approved.as_str())
        );
        assert!(approved_target_unchanged(
            "lab",
            Some(&approved),
            profile_identity(&profile).as_deref()
        )
        .is_ok());
        let mut edited = profile.clone();
        edited["host"] = serde_json::json!("b.example");
        let refused =
            approved_target_unchanged("lab", Some(&approved), profile_identity(&edited).as_deref())
                .unwrap_err();
        assert!(
            refused.contains("changed after the call was approved"),
            "{refused}"
        );
        // A call with no approval behind it (a read) is not bound.
        assert!(
            approved_target_unchanged("lab", None, profile_identity(&edited).as_deref()).is_ok()
        );
    }

    /// The CLI agent and MCP resolve like the desktop: an id first, then a
    /// name, so a profile named like another's id never stands for it.
    /// A Felicloud or Murena profile saved with the old preset `basePath`
    /// opens at the root through MCP, not at the WebDAV root a second time
    /// below the one its host URL carries; any other start folder is kept.
    #[test]
    fn a_legacy_hosted_nextcloud_start_folder_opens_at_the_root() {
        for id in ["felicloud", "murena"] {
            let legacy = serde_json::json!({
                "providerId": id,
                "username": "alice",
                "initialPath": "/remote.php/dav/files/alice/",
            });
            assert_eq!(profile_initial_path(&legacy), "/", "{id}");
            let sub = serde_json::json!({
                "providerId": id,
                "username": "alice",
                "initialPath": "/remote.php/dav/files/alice/Documents",
            });
            assert_eq!(
                profile_initial_path(&sub),
                "/remote.php/dav/files/alice/Documents",
                "{id}"
            );
        }
        let plain = serde_json::json!({ "providerId": "custom-webdav", "initialPath": "/remote.php/dav/files/alice/", "username": "alice" });
        assert_eq!(profile_initial_path(&plain), "/remote.php/dav/files/alice/");
        assert_eq!(profile_initial_path(&serde_json::json!({})), "/");
        let jianguoyun = |host: &str, initial: &str| {
            serde_json::json!({
                "providerId": "jianguoyun",
                "host": host,
                "initialPath": initial,
            })
        };
        // The old Jianguoyun preset saved `/dav/` under a server URL already
        // ending in `/dav`: a plain profile opens at the root, as the CLI and
        // the GUI open it; a profile with an encrypted folder bound keeps it.
        let old_host = "https://dav.jianguoyun.com/dav";
        assert_eq!(profile_initial_path(&jianguoyun(old_host, "/dav/")), "/");
        let mut bound_old = jianguoyun(old_host, "/dav/");
        bound_old["aeroCryptOverlay"] = serde_json::json!({ "enabled": true });
        assert_eq!(profile_initial_path(&bound_old), "/dav/");
        assert_eq!(
            profile_initial_path(&jianguoyun(old_host, "/dav/projects")),
            "/dav/projects"
        );
        // Under a server URL without that path, `/dav` is a folder of its own.
        assert_eq!(
            profile_initial_path(&jianguoyun("https://dav.jianguoyun.com", "/dav/")),
            "/dav/"
        );
        // A crypt-bound profile opens where a plain one does: its overlay
        // folder is read by the same rule, so both are the root.
        let bound = serde_json::json!({
            "providerId": "murena",
            "username": "alice",
            "initialPath": "/remote.php/dav/files/{username}/",
            "aeroCryptOverlay": { "enabled": true, "kind": "rclone-crypt" },
        });
        assert_eq!(profile_initial_path(&bound), "/");
        assert_eq!(
            crate::crypt_overlay_provider::profile_overlay_scope(&bound),
            "/"
        );
        // A start folder set but empty stays empty, as the connect reads it.
        assert_eq!(
            profile_initial_path(&serde_json::json!({ "initialPath": "" })),
            ""
        );
    }

    #[test]
    fn find_unique_profile_takes_an_id_over_a_profile_named_like_it() {
        let profiles = vec![
            serde_json::json!({"id": "srv_1", "name": "srv_2"}),
            serde_json::json!({"id": "srv_2", "name": "Lab"}),
        ];
        let id = |query: &str| {
            find_unique_profile(&profiles, query).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(id("srv_2"), "srv_2");
        assert_eq!(id("lab"), "srv_2");
        assert_eq!(id("SRV_2"), "srv_1");
    }

    /// MI-02 regression pin: the five providers the resources surface
    /// announced but the pool could not build must map, in every spelling the
    /// CLI accepts.
    #[test]
    fn announced_providers_are_buildable_by_the_pool() {
        let cases = [
            ("immich", ProviderType::Immich),
            ("twake", ProviderType::Twake),
            ("Twake-Drive", ProviderType::Twake),
            ("imagekit", ProviderType::ImageKit),
            ("image_kit", ProviderType::ImageKit),
            (" image-kit ", ProviderType::ImageKit),
            ("uploadcare", ProviderType::Uploadcare),
            ("upload_care", ProviderType::Uploadcare),
            ("Upload-Care", ProviderType::Uploadcare),
            ("cloudinary", ProviderType::Cloudinary),
            ("dosya", ProviderType::Dosya),
            ("Dosya", ProviderType::Dosya),
            ("b2", ProviderType::Backblaze),
            ("backblaze", ProviderType::Backblaze),
            ("backblazeb2", ProviderType::Backblaze),
            ("backblaze_b2", ProviderType::Backblaze),
            ("Backblaze B2", ProviderType::Backblaze),
            ("google_drive", ProviderType::GoogleDrive),
            ("Google-Drive", ProviderType::GoogleDrive),
        ];
        for (protocol, expected) in cases {
            assert_eq!(
                protocol_to_provider_type(protocol),
                Some(expected),
                "profile protocol '{protocol}' must build its announced provider"
            );
        }
    }

    /// The mapping is case-insensitive and keeps the pre-existing arms.
    #[test]
    fn existing_arms_survive_the_extraction() {
        assert_eq!(protocol_to_provider_type("sftp"), Some(ProviderType::Sftp));
        assert_eq!(
            protocol_to_provider_type("WebDAV"),
            Some(ProviderType::WebDav)
        );
        assert_eq!(protocol_to_provider_type("S3"), Some(ProviderType::S3));
        assert_eq!(
            protocol_to_provider_type("swift"),
            Some(ProviderType::Swift)
        );
        assert_eq!(protocol_to_provider_type("box"), Some(ProviderType::Box));
        assert_eq!(
            protocol_to_provider_type("4shared"),
            Some(ProviderType::FourShared)
        );
        assert_eq!(protocol_to_provider_type("definitely-not-a-protocol"), None);
    }

    /// The DAV multistatus a `Depth: 0` PROPFIND gets for a collection.
    fn dav_collection_doc(href: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:"><d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getcontentlength>0</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
        )
    }

    /// The DAV multistatus a `Depth: 1` PROPFIND gets for the collection at
    /// `self_href`: itself plus `children` as `(name, is_dir)`.
    fn dav_listing_doc(self_href: &str, children: &[(&str, bool)]) -> String {
        let mut doc = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>{self_href}</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#
        );
        for (name, is_dir) in children {
            let href = if *is_dir {
                format!("{self_href}{name}/")
            } else {
                format!("{self_href}{name}")
            };
            let resourcetype = if *is_dir {
                "<d:resourcetype><d:collection/></d:resourcetype>"
            } else {
                "<d:resourcetype/>"
            };
            doc.push_str(&format!(
                r#"<d:response><d:href>{href}</d:href><d:propstat><d:prop>{resourcetype}<d:getcontentlength>1</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#
            ));
        }
        doc.push_str("</d:multistatus>");
        doc
    }

    /// Scripted PROPFIND answers of the local WebDAV server, keyed by
    /// (path, Depth header): status and body.
    type DavScript = std::collections::HashMap<(String, String), (u16, String)>;

    /// Every request [`serve_dav_script`] answered, as (method, path, Depth,
    /// status), for a test that must show which reply the probe received.
    /// Each fixture test runs in its own child process.
    static DAV_SERVED: std::sync::Mutex<Vec<(String, String, String, u16)>> =
        std::sync::Mutex::new(Vec::new());

    // A zero status holds the reply until the client drops the request.
    // Preview fixtures run in separate processes, each with its own signal.
    static LISTING_BLOCKED: tokio::sync::Notify = tokio::sync::Notify::const_new();

    /// A local WebDAV server answering the scripted PROPFINDs: only a
    /// PROPFIND gets a scripted reply (a 3xx one redirects to its body; any
    /// other method 405, so a probe or
    /// listing that stopped sending PROPFIND cannot pass), and an unscripted
    /// one 404. It stays up until the test's runtime ends: the provider the
    /// factory returns still has to connect to it.
    async fn serve_dav_script(script: DavScript) -> std::net::SocketAddr {
        serve_dav_shared(std::sync::Arc::new(std::sync::Mutex::new(script))).await
    }

    /// [`serve_dav_script`] on a script the test may change while it runs.
    async fn serve_dav_shared(
        script: std::sync::Arc<std::sync::Mutex<DavScript>>,
    ) -> std::net::SocketAddr {
        let app = axum::Router::new().fallback(axum::routing::any(
            move |method: axum::http::Method,
                  uri: axum::http::Uri,
                  headers: axum::http::HeaderMap| {
                let script = script.clone();
                async move {
                    use axum::response::IntoResponse;
                    let depth = headers
                        .get("depth")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let path = uri.path().to_string();
                    let (status, body) = if method.as_str() != "PROPFIND" {
                        (405, String::new())
                    } else {
                        script
                            .lock()
                            .unwrap()
                            .get(&(path.clone(), depth.clone()))
                            .cloned()
                            .unwrap_or((404, String::new()))
                    };
                    DAV_SERVED
                        .lock()
                        .unwrap()
                        .push((method.to_string(), path, depth, status));
                    if status == 0 {
                        LISTING_BLOCKED.notify_one();
                        return std::future::pending().await;
                    }
                    let status = axum::http::StatusCode::from_u16(status).unwrap();
                    if status.is_redirection() {
                        // A redirect's script body is its target.
                        return (
                            status,
                            [(axum::http::header::LOCATION, body)],
                            String::new(),
                        )
                            .into_response();
                    }
                    (status, body).into_response()
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        addr
    }

    /// The Jianguoyun `dav` probe end to end through the real pool connect:
    /// temp config dir, unlocked test vault, the profile stored for the
    /// active account, a local WebDAV server answering the scripted
    /// PROPFINDs, then `create_provider_from_vault_with_reader`. Returns the
    /// built provider (not yet connected), the settled profile, the probe's
    /// answer and the answer stored back for the account.
    #[allow(clippy::type_complexity)]
    async fn connect_jgyun_dav_profile(
        stored: serde_json::Value,
        script: DavScript,
    ) -> (
        Box<dyn StorageProvider>,
        serde_json::Value,
        Option<bool>,
        Option<String>,
        tempfile::TempDir,
    ) {
        let (result, stored_field, dir) =
            connect_jgyun_dav_profile_approved(stored, script, false).await;
        let (provider, _name, _proto, _deadline, settled_profile, _user, settled, _login) =
            result.expect("the pool connect must build");
        (provider, settled_profile, settled, stored_field, dir)
    }

    /// [`connect_jgyun_dav_profile`] for a call approved (`approved`) against
    /// the profile as stored before the probe, its build result returned as
    /// it is.
    #[allow(clippy::type_complexity)]
    async fn connect_jgyun_dav_profile_approved(
        stored: serde_json::Value,
        script: DavScript,
        approved: bool,
    ) -> (
        Result<
            (
                Box<dyn StorageProvider>,
                String,
                String,
                Option<i64>,
                serde_json::Value,
                Option<i64>,
                Option<bool>,
                VaultTarget,
            ),
            String,
        >,
        Option<String>,
        tempfile::TempDir,
    ) {
        connect_jgyun_dav_case(
            stored,
            script,
            DavCase {
                approved,
                ..DavCase::default()
            },
        )
        .await
    }

    /// How [`connect_jgyun_dav_case`] runs the pool connect.
    #[derive(Default)]
    struct DavCase {
        /// The call was approved against the profile as stored before it.
        approved: bool,
        /// What every profile read after the first one returns (the
        /// factory's read again after the probe), from the stored profile;
        /// None reads it unchanged.
        later_reads: Option<fn(&serde_json::Value) -> Vec<serde_json::Value>>,
        /// The profile database cannot be written while the call runs.
        read_only_store: bool,
        /// Another writer holds the profile-list lock; the call is raced
        /// against a tool timeout that fires once the answer's write waits
        /// for it. The result is `Err(TOOL_TIMED_OUT)` when the timeout won.
        timeout_at_the_lock: bool,
        /// Another writer holds the profile-list lock while the answer's
        /// write is queued, but no tool timeout ends the call: the record
        /// wait expires and the call goes on with the write still unsaved.
        expire_record_wait: bool,
    }

    /// The marker [`DavCase::timeout_at_the_lock`] returns when the tool
    /// timeout ended the call.
    const TOOL_TIMED_OUT: &str = "tool timeout";

    /// [`connect_jgyun_dav_profile_approved`] for any [`DavCase`].
    #[allow(clippy::type_complexity)]
    async fn connect_jgyun_dav_case(
        stored: serde_json::Value,
        script: DavScript,
        case: DavCase,
    ) -> (
        Result<
            (
                Box<dyn StorageProvider>,
                String,
                String,
                Option<i64>,
                serde_json::Value,
                Option<i64>,
                Option<bool>,
                VaultTarget,
            ),
            String,
        >,
        Option<String>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let previous_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let previous_passphrase = std::env::var_os("AEROFTP_USER_PASSPHRASE");
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav pool master").unwrap();
        CredentialStore::unlock_with_master("synthetic dav pool master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user_id = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let addr = serve_dav_script(script).await;

        // The stored profile and the one the pool matches name the same
        // endpoint, the local server: `record` refuses an answer probed
        // against another host.
        let mut profile = stored;
        profile["host"] = serde_json::json!(format!("http://{addr}/dav"));
        crate::user_partitions::cli_replace_server_profiles_for_user(
            &store,
            user_id,
            &[profile.clone()],
        )
        .unwrap();
        // What an approval taken before the connect saw.
        // The pool's own lookup identity is always there; an approval only
        // when the call was approved.
        let lookup = profile_identity(&profile).unwrap();
        let approval = case.approved.then(|| lookup.clone());
        let db = crate::user_partitions::cli_db_path().unwrap();
        let set_read_only = |read_only: bool| {
            let mut permissions = std::fs::metadata(&db).unwrap().permissions();
            permissions.set_readonly(read_only);
            std::fs::set_permissions(&db, permissions).unwrap();
        };
        if case.read_only_store {
            set_read_only(true);
        }
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let later_reads = case.later_reads;
        let connect = create_provider_from_vault_with_reader(
            "dav",
            Some(lookup.as_str()),
            approval.as_deref(),
            None,
            {
                let profile = profile.clone();
                move |_, _| {
                    let first = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                    Ok(match later_reads {
                        Some(later) if !first => later(&profile),
                        _ => vec![profile.clone()],
                    })
                }
            },
            false,
            |_, _, _| Ok("fixture-secret".to_string()),
            None,
        );
        let result = if case.timeout_at_the_lock {
            let held = crate::user_partitions::ProfileListLock::acquire_for_path(&db).unwrap();
            let (blocked_tx, blocked_rx) = tokio::sync::oneshot::channel();
            *crate::user_partitions::PROFILE_LIST_LOCK_BLOCKED
                .lock()
                .unwrap() = Some(Box::new(move || {
                let _ = blocked_tx.send(std::time::Instant::now());
            }));
            // The tool timeout fires once the answer's write is waiting for
            // the lock: it must end the call there, well before the lock
            // wait (300 ms in tests) gives up. A call that waits for the
            // write inside its own future cannot be ended before it.
            let timeout = async {
                tokio::time::timeout(std::time::Duration::from_secs(5), blocked_rx)
                    .await
                    .expect("the answer's write never waited for the lock")
                    .unwrap()
            };
            let raced = tokio::select! {
                built = connect => Ok(built),
                fired = timeout => Err(fired),
            };
            let result = match raced {
                Ok(built) => built,
                Err(fired) => {
                    assert!(
                        fired.elapsed() < std::time::Duration::from_millis(150),
                        "the tool timeout waited for the lock: {:?}",
                        fired.elapsed()
                    );
                    Err(TOOL_TIMED_OUT.to_string())
                }
            };
            drop(held);
            result
        } else if case.expire_record_wait {
            crate::jianguoyun_dav_folder::QUEUED_WRITE_IN_TEST
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let held = crate::user_partitions::ProfileListLock::acquire_for_path(&db).unwrap();
            let built = connect.await;
            drop(held);
            crate::jianguoyun_dav_folder::QUEUED_WRITE_IN_TEST
                .store(false, std::sync::atomic::Ordering::SeqCst);
            built
        } else {
            connect.await
        };
        if case.read_only_store {
            set_read_only(false);
        }
        let stored_field =
            crate::user_partitions::cli_list_server_profiles_for_user(&store, user_id)
                .unwrap()
                .into_iter()
                .find(|p| p.get("id").and_then(|v| v.as_str()) == Some("srv_dav"))
                .and_then(|p| {
                    p.get(crate::jianguoyun_dav_folder::FIELD)
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                });
        match previous_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match previous_passphrase {
            Some(v) => std::env::set_var("AEROFTP_USER_PASSPHRASE", v),
            None => std::env::remove_var("AEROFTP_USER_PASSPHRASE"),
        }
        CredentialStore::clear_cache();
        (result, stored_field, dir)
    }

    /// The old-preset Jianguoyun profile the probe tests share: `/dav` start
    /// folder under a `/dav` server URL path, no answer yet.
    fn jgyun_dav_profile(field: Option<&str>) -> serde_json::Value {
        let mut profile = serde_json::json!({
            "id": "srv_dav",
            "name": "dav",
            "providerId": "jianguoyun",
            "protocol": "webdav",
            "host": "https://dav.jianguoyun.com/dav",
            "port": 443,
            "username": "a@b.c",
            "initialPath": "/dav/",
        });
        if let Some(field) = field {
            profile[crate::jianguoyun_dav_folder::FIELD] = serde_json::json!(field);
        }
        profile
    }

    /// The PROPFINDs every connect of the fixture profile makes before its
    /// own work: the single-file probe on the URL verbatim and the connect
    /// probe on the endpoint, both Depth 0, answered as collections.
    fn dav_connect_answers() -> DavScript {
        let mut script = DavScript::new();
        for path in ["/dav", "/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        script
    }

    /// F2/T1/T8 (a): a stored "present" the server contradicts is learned
    /// again BEFORE the real provider is built: the answer becomes "absent",
    /// is stored, and the provider opens the account root `/`, so `pwd` and
    /// `list("/")` see the endpoint's own children.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn present_to_absent_reopens_account_root() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::present_to_absent_reopens_account_root",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        // No `dav` folder inside the endpoint: both stat forms 404.
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert((path.to_string(), "0".to_string()), (404, String::new()));
        }
        script.insert(
            ("/dav/".to_string(), "1".to_string()),
            (
                207,
                dav_listing_doc("/dav/", &[("account-root.txt", false)]),
            ),
        );
        let (mut provider, settled_profile, settled, stored_field, _dir) =
            connect_jgyun_dav_profile(jgyun_dav_profile(Some("present")), script).await;
        assert_eq!(settled, Some(false));
        assert_eq!(
            settled_profile[crate::jianguoyun_dav_folder::FIELD],
            serde_json::json!("absent")
        );
        assert_eq!(stored_field.as_deref(), Some("absent"));
        provider.connect().await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/");
        let entries = provider.list("/").await.unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["account-root.txt"], "{names:?}");
    }

    /// A server that answers the `dav` lookup with the row of another
    /// resource (the account root `/dav/`, a proxy's own row) confirms
    /// nothing about `dav`: the one row's href must name the path asked
    /// for, so no answer is recorded and the current rule decides.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_dav_answer_whose_row_names_another_resource_records_nothing() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_dav_answer_whose_row_names_another_resource_records_nothing",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc("/dav/")),
            );
        }
        let (_provider, _settled_profile, settled, stored_field, _dir) =
            connect_jgyun_dav_profile(jgyun_dav_profile(None), script).await;
        // The probe asked about `/dav/dav` and got the reply that names the
        // other resource: that reply, not an early exit, left it unknown.
        assert!(
            DAV_SERVED
                .lock()
                .unwrap()
                .iter()
                .any(|(method, path, depth, status)| method == "PROPFIND"
                    && path == "/dav/dav"
                    && depth == "0"
                    && *status == 207),
            "{:?}",
            DAV_SERVED.lock().unwrap()
        );
        assert_eq!(settled, None);
        assert_eq!(stored_field, None);
    }

    /// Review on #1712 (I4363), through the real `aeroftp_sync_tree`
    /// handler (`sync_tree_core` and its final notification): a preview of
    /// L/child, which resolved to A/child before its scan, sees L
    /// retargeted to B at the final notification. It publishes no record,
    /// neither for A/child nor for B/child; the same preview with the link
    /// left alone records the folder it scanned.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_preview_retargeted_at_its_final_notification_publishes_nothing() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_preview_retargeted_at_its_final_notification_publishes_nothing",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        // The sync local-path policy resolves HOME; the isolated child
        // inherits whatever HOME the parallel parent run happens to hold,
        // which may name a deleted temp folder. Point it at this fixture's
        // own existing folder, as `sync_preview_case` does.
        std::env::set_var("HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic sync link master").unwrap();
        CredentialStore::unlock_with_master("synthetic sync link master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert((path.to_string(), "0".to_string()), (404, String::new()));
        }
        script.insert(
            ("/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/", &[])),
        );
        let script = std::sync::Arc::new(std::sync::Mutex::new(script));
        let addr = serve_dav_shared(script).await;
        let mut profile = jgyun_dav_profile(None);
        profile["host"] = serde_json::json!(format!("http://{addr}/dav"));
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
            .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            user,
            "server_srv_dav",
            "server",
            "fixture-secret",
        )
        .unwrap();

        let root = tempfile::TempDir::new().unwrap();
        for side in ["A/child", "B/child"] {
            std::fs::create_dir_all(root.path().join(side)).unwrap();
            std::fs::write(root.path().join(side).join("kept.txt"), b"local").unwrap();
        }
        let link = root.path().join("L");
        std::os::unix::fs::symlink(root.path().join("A"), &link).unwrap();
        let through_link = link.join("child").to_string_lossy().into_owned();
        let a_child = root.path().join("A/child").to_string_lossy().into_owned();
        let b_child = root.path().join("B/child").to_string_lossy().into_owned();
        let pool = std::sync::Arc::new(ConnectionPool::new(2, std::time::Duration::from_secs(60)));
        let limiter = crate::mcp::security::RateLimiter::new();
        let preview = serde_json::json!({
            "server": "srv_dav",
            "local_dir": through_link,
            "remote_dir": "/",
            "direction": "upload",
            "dry_run": true,
        });

        let (retarget_link, retarget_to) = (link.clone(), root.path().join("B"));
        *crate::mcp::tools::AFTER_SYNC_FINISHED.lock().unwrap() = Some(Box::new(move || {
            std::fs::remove_file(&retarget_link).unwrap();
            std::os::unix::fs::symlink(&retarget_to, &retarget_link).unwrap();
        }));
        let (value, is_error) =
            crate::mcp::tools::execute_tool("aeroftp_sync_tree", &preview, &pool, &limiter, None)
                .await;
        assert!(!is_error, "{value}");
        assert_eq!(value["errors"].as_array().map(Vec::len), Some(0), "{value}");
        assert_eq!(
            value["preview_applicable"],
            serde_json::json!(false),
            "the refused publication is visible to the caller: {value}"
        );
        assert!(value["preview_notice"].as_str().is_some(), "{value}");
        assert!(
            crate::mcp::tools::AFTER_SYNC_FINISHED
                .lock()
                .unwrap()
                .is_none(),
            "the barrier ran inside the handler"
        );
        let recorded =
            |local: &str| crate::mcp::tools::recorded_preview_start("srv_dav", local, "/");
        assert_eq!(recorded(&a_child), None, "the folder it scanned");
        assert_eq!(recorded(&b_child), None, "the folder the link moved to");

        // Control: the link left alone (now at B), the preview records the
        // folder it scanned.
        let (value, is_error) =
            crate::mcp::tools::execute_tool("aeroftp_sync_tree", &preview, &pool, &limiter, None)
                .await;
        assert!(!is_error, "{value}");
        assert_eq!(
            value["preview_applicable"],
            serde_json::json!(true),
            "{value}"
        );
        assert_eq!(recorded(&b_child).as_deref(), Some("/"));
        assert_eq!(recorded(&a_child), None);
        CredentialStore::clear_cache();
    }

    /// Review on #1712 (comment 4899232717), end to end through the real
    /// handler: a preview whose local folder moved during its scan returns
    /// success but is marked not applicable and publishes no record. An
    /// apply on the folder the link moved to, with the `present` answer
    /// already saved before the apply so the apply's own connect does not
    /// move, is refused because no completed preview is on record for that
    /// sync, and nothing is synced. The unchanged-link control still
    /// previews and applies.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_retargeted_preview_then_an_apply_on_the_moved_to_folder_is_refused() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_retargeted_preview_then_an_apply_on_the_moved_to_folder_is_refused",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::set_var("HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic sync retarget master").unwrap();
        CredentialStore::unlock_with_master("synthetic sync retarget master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        // The probe stays inconclusive: no answer is saved, so the
        // connection opens the account root `/`.
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert((path.to_string(), "0".to_string()), (500, String::new()));
        }
        script.insert(
            ("/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/", &[("dav", true)])),
        );
        script.insert(
            ("/dav/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/dav/", &[("orphan.txt", false)])),
        );
        let script = std::sync::Arc::new(std::sync::Mutex::new(script));
        let addr = serve_dav_shared(script.clone()).await;
        let mut profile = jgyun_dav_profile(None);
        profile["host"] = serde_json::json!(format!("http://{addr}/dav"));
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
            .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            user,
            "server_srv_dav",
            "server",
            "fixture-secret",
        )
        .unwrap();

        let root = tempfile::TempDir::new().unwrap();
        for side in ["A/child", "B/child"] {
            std::fs::create_dir_all(root.path().join(side)).unwrap();
            std::fs::write(root.path().join(side).join("kept.txt"), b"local").unwrap();
        }
        let link = root.path().join("L");
        std::os::unix::fs::symlink(root.path().join("A"), &link).unwrap();
        let through_link = link.join("child").to_string_lossy().into_owned();
        let a_child = root.path().join("A/child").to_string_lossy().into_owned();
        let b_child = root.path().join("B/child").to_string_lossy().into_owned();
        let pool = std::sync::Arc::new(ConnectionPool::new(2, std::time::Duration::from_secs(60)));
        let limiter = crate::mcp::security::RateLimiter::new();
        let sync = |local_dir: &str, dry_run: bool| {
            serde_json::json!({
                "server": "srv_dav",
                "local_dir": local_dir,
                "remote_dir": "/",
                "direction": "upload",
                "delete_orphans": true,
                "dry_run": dry_run,
            })
        };
        let refused = |result: &serde_json::Value| result.to_string().contains("preview again");
        let recorded =
            |local: &str| crate::mcp::tools::recorded_preview_start("srv_dav", local, "/");

        // Control: the link left alone, the preview records the folder it
        // scanned and the apply runs there.
        let (value, is_error) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(&through_link, true),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(!is_error, "{value}");
        assert_eq!(
            value["preview_applicable"],
            serde_json::json!(true),
            "{value}"
        );
        assert_eq!(recorded(&a_child).as_deref(), Some("/"));
        let before = dav_writes();
        let (applied, _) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(&through_link, false),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(!refused(&applied), "{applied}");
        assert!(
            dav_writes() > before,
            "the control apply ran: {:?}",
            DAV_SERVED.lock().unwrap()
        );

        // The retarget: L moves to B at the preview's final notification.
        let (retarget_link, retarget_to) = (link.clone(), root.path().join("B"));
        *crate::mcp::tools::AFTER_SYNC_FINISHED.lock().unwrap() = Some(Box::new(move || {
            std::fs::remove_file(&retarget_link).unwrap();
            std::os::unix::fs::symlink(&retarget_to, &retarget_link).unwrap();
        }));
        let (value, is_error) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(&through_link, true),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(!is_error, "{value}");
        assert_eq!(
            value["preview_applicable"],
            serde_json::json!(false),
            "the refused publication is visible to the caller: {value}"
        );
        assert!(value["preview_notice"].as_str().is_some(), "{value}");
        assert_eq!(
            recorded(&a_child).as_deref(),
            Some("/"),
            "the earlier record stands"
        );
        assert_eq!(
            recorded(&b_child),
            None,
            "nothing published for the folder the link moved to"
        );

        // The `present` answer is saved before the apply, so the apply's own
        // connect opens `/dav/` without moving: the refusal can only come
        // from the missing preview record.
        save_present_before_preview();
        let before = dav_writes();
        let (apply, apply_error) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(&b_child, false),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(apply_error && refused(&apply), "{apply}");
        assert!(
            apply.to_string().contains("No completed preview"),
            "{apply}"
        );
        assert!(
            !apply.to_string().contains("while this call connected"),
            "the refusal is the missing record, not the apply's own connect: {apply}"
        );
        assert_eq!(
            dav_writes(),
            before,
            "nothing was synced: {:?}",
            DAV_SERVED.lock().unwrap()
        );
        CredentialStore::clear_cache();
    }

    /// A standalone `aeroftp_sync_tree` apply runs on the folder its preview
    /// showed (review on #1712): the preview's probe is inconclusive, so it
    /// runs against the account root; the apply's probe then confirms the
    /// real `dav` folder, which would make the same `remote_dir` name another
    /// folder, with orphan deletion on. The apply is refused before any
    /// change, and so is the next one, still bound to the old preview; a new
    /// preview against the moved folder lets the apply run.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_sync_apply_never_runs_on_a_folder_its_preview_did_not_show() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_sync_apply_never_runs_on_a_folder_its_preview_did_not_show",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        // The sync local-path policy resolves HOME; the isolated child
        // inherits whatever HOME the parallel parent run happens to hold,
        // which may name a deleted temp folder. Point it at this fixture's
        // own existing folder, as `sync_preview_case` does.
        std::env::set_var("HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic sync preview master").unwrap();
        CredentialStore::unlock_with_master("synthetic sync preview master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;

        let mut script = dav_connect_answers();
        // The probe of the real `dav` folder fails: no certain answer.
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert((path.to_string(), "0".to_string()), (500, String::new()));
        }
        script.insert(
            ("/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/", &[("dav", true)])),
        );
        script.insert(
            ("/dav/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/dav/", &[("orphan.txt", false)])),
        );
        let script = std::sync::Arc::new(std::sync::Mutex::new(script));
        let addr = serve_dav_shared(script.clone()).await;
        let mut profile = jgyun_dav_profile(None);
        profile["host"] = serde_json::json!(format!("http://{addr}/dav"));
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
            .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            user,
            "server_srv_dav",
            "server",
            "fixture-secret",
        )
        .unwrap();

        let local = tempfile::TempDir::new().unwrap();
        std::fs::write(local.path().join("kept.txt"), b"local").unwrap();
        let pool = std::sync::Arc::new(ConnectionPool::new(2, std::time::Duration::from_secs(60)));
        let limiter = crate::mcp::security::RateLimiter::new();
        let sync = |dry_run: bool| {
            serde_json::json!({
                "server": "srv_dav",
                "local_dir": local.path().to_string_lossy(),
                "remote_dir": "/",
                "direction": "upload",
                "delete_orphans": true,
                "dry_run": dry_run,
            })
        };
        let refused = |result: &serde_json::Value| result.to_string().contains("preview again");
        let writes = || {
            DAV_SERVED
                .lock()
                .unwrap()
                .iter()
                .filter(|(method, ..)| method != "PROPFIND")
                .count()
        };

        // A preview assertion must prove a plan for the folder the preview
        // ran against, not merely the absence of a refusal (review on #1712,
        // comment 4893376619): success envelope, no scan errors, and the
        // delete candidates of the account-root plan name no `orphan.txt`
        // at the sync root (the moved folder's orphan is `dav/orphan.txt`
        // from here, if the walk recurses at all).
        let delete_paths = |value: &serde_json::Value| -> Vec<String> {
            value["plan_by_op"]["delete"]
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| entry["path"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let assert_successful_preview = |value: &serde_json::Value, is_error: bool| {
            assert!(!is_error, "{value}");
            assert_eq!(value["dry_run"], serde_json::json!(true), "{value}");
            assert_eq!(value["errors"].as_array().map(Vec::len), Some(0), "{value}");
        };
        let (preview, preview_error) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(true),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(!refused(&preview), "{preview}");
        assert_successful_preview(&preview, preview_error);
        assert!(
            !delete_paths(&preview)
                .iter()
                .any(|path| path == "orphan.txt"),
            "{preview}"
        );

        // The server now confirms the real `dav` folder.
        for path in ["/dav/dav", "/dav/dav/"] {
            script.lock().unwrap().insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let (apply, apply_error) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(false),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(apply_error && refused(&apply), "{apply}");
        assert_eq!(writes(), 0, "{:?}", DAV_SERVED.lock().unwrap());
        // The answer was saved by that connect: the next apply does not move
        // the folder itself, but the preview still showed the account root.
        let (again, again_error) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(false),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(again_error && refused(&again), "{again}");
        assert_eq!(writes(), 0, "{:?}", DAV_SERVED.lock().unwrap());

        // A preview of the moved folder, then the apply runs there. Its plan
        // reflects the moved folder: `orphan.txt` is a delete candidate at
        // the sync root only in this second plan (comment 4893376619).
        let (preview, preview_error) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(true),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(!refused(&preview), "{preview}");
        assert_successful_preview(&preview, preview_error);
        assert!(
            delete_paths(&preview)
                .iter()
                .any(|path| path == "orphan.txt"),
            "{preview}"
        );
        let (applied, _) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(false),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(!refused(&applied), "{applied}");
        assert!(
            writes() > 0,
            "the apply ran: {:?}",
            DAV_SERVED.lock().unwrap()
        );

        // An apply nobody previewed, on a connection of its own whose answer
        // moves the folder (the real `dav` folder is gone now): refused, as
        // the folder remote_dir names changed under the call itself.
        pool.close_one("srv_dav").await;
        for path in ["/dav/dav", "/dav/dav/"] {
            script
                .lock()
                .unwrap()
                .insert((path.to_string(), "0".to_string()), (404, String::new()));
        }
        let unpreviewed = tempfile::TempDir::new().unwrap();
        std::fs::write(unpreviewed.path().join("new.txt"), b"local").unwrap();
        let before = writes();
        let (moved, moved_error) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &serde_json::json!({
                "server": "srv_dav",
                "local_dir": unpreviewed.path().to_string_lossy(),
                "remote_dir": "/",
                "direction": "upload",
                "delete_orphans": true,
                "dry_run": false,
            }),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(moved_error && refused(&moved), "{moved}");
        assert!(
            moved.to_string().contains("while this call connected"),
            "{moved}"
        );
        assert_eq!(writes(), before, "{:?}", DAV_SERVED.lock().unwrap());
        CredentialStore::clear_cache();
    }

    /// The collection fixture of the destination tests: a temp vault with
    /// one plain WebDAV profile `srv_coll` (no preset, so no `dav` probe) on
    /// a local server that serves two real collections, `/team-a` (empty)
    /// and `/team-b` (holding `orphan.txt`). `host_path` is the path the
    /// host URL carries of its own; `base` the profile's `options.basePath`.
    struct CollectionCase {
        pool: std::sync::Arc<ConnectionPool>,
        limiter: crate::mcp::security::RateLimiter,
        local: tempfile::TempDir,
        addr: std::net::SocketAddr,
        user: i64,
        _config: tempfile::TempDir,
    }

    async fn collection_case(host_path: &str, base: &str) -> CollectionCase {
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::set_var("HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic collection master").unwrap();
        CredentialStore::unlock_with_master("synthetic collection master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let mut script = DavScript::new();
        for (collection, children) in [
            ("/team-a", &[][..]),
            ("/team-b", &[("orphan.txt", false)][..]),
        ] {
            for path in [collection.to_string(), format!("{collection}/")] {
                script.insert(
                    (path.clone(), "0".to_string()),
                    (207, dav_collection_doc(&path)),
                );
            }
            let listed = format!("{collection}/");
            script.insert(
                (listed.clone(), "1".to_string()),
                (207, dav_listing_doc(&listed, children)),
            );
        }
        let addr = serve_dav_script(script).await;
        crate::user_partitions::store_credential_for_user(
            &store,
            user,
            "server_srv_coll",
            "server",
            "fixture-secret",
        )
        .unwrap();
        let case = CollectionCase {
            pool: std::sync::Arc::new(ConnectionPool::new(2, std::time::Duration::from_secs(60))),
            limiter: crate::mcp::security::RateLimiter::new(),
            local: tempfile::TempDir::new().unwrap(),
            addr,
            user,
            _config: dir,
        };
        std::fs::write(case.local.path().join("kept.txt"), b"local").unwrap();
        save_collection_profile(&case, host_path, base);
        case
    }

    /// Save `srv_coll` with `host_path` on its host and `base` as its
    /// `options.basePath`; nothing else of the profile changes.
    fn save_collection_profile(case: &CollectionCase, host_path: &str, base: &str) {
        let store = CredentialStore::from_cache().unwrap();
        let profile = serde_json::json!({
            "id": "srv_coll",
            "name": "collections",
            "protocol": "webdav",
            "host": format!("http://{}{host_path}", case.addr),
            "username": "coll-sentinel-user",
            "initialPath": "/",
            "options": {"basePath": base},
        });
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, case.user, &[profile])
            .unwrap();
    }

    async fn sync_collection(case: &CollectionCase, dry_run: bool) -> (serde_json::Value, bool) {
        crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &serde_json::json!({
                "server": "srv_coll",
                "local_dir": case.local.path().to_string_lossy(),
                "remote_dir": "/",
                "direction": "upload",
                "delete_orphans": true,
                "dry_run": dry_run,
            }),
            &case.pool,
            &case.limiter,
            None,
        )
        .await
    }

    /// Every request but a PROPFIND the local server received: a PUT, MOVE,
    /// DELETE or MKCOL, as (method, path).
    fn collection_writes() -> Vec<(String, String)> {
        DAV_SERVED
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, ..)| method != "PROPFIND")
            .map(|(method, path, ..)| (method.clone(), path.clone()))
            .collect()
    }

    /// The sync handler's admission of an apply of the fixture's sync, as
    /// it runs inside the pool: on a connection already pooled when one is
    /// (the handler drops its own entry first, so only a concurrent caller
    /// pools one in time), else on a new one.
    async fn admit_collection_apply(case: &CollectionCase) -> Result<OpenedAt, String> {
        let local_dir = case.local.path().to_string_lossy().into_owned();
        case.pool
            .get_provider_admitted("srv_coll", None, |opened| {
                crate::mcp::tools::sync_runs_where_previewed_in_test(
                    "srv_coll", &local_dir, "/", false, opened,
                )
            })
            .await
            .map(|(_, opened)| opened)
    }

    /// The requests the pooled `srv_coll` connection served.
    async fn pooled_requests(case: &CollectionCase) -> Option<u64> {
        case.pool
            .status()
            .await
            .iter()
            .find(|entry| entry["profile_id"] == "srv_coll")
            .and_then(|entry| entry["requests_served"].as_u64())
    }

    fn plan_deletes(value: &serde_json::Value) -> Vec<String> {
        value["plan_by_op"]["delete"]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry["path"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn assert_collection_preview(value: &serde_json::Value, is_error: bool) {
        assert!(!is_error, "{value}");
        assert_eq!(value["dry_run"], serde_json::json!(true), "{value}");
        assert_eq!(value["errors"].as_array().map(Vec::len), Some(0), "{value}");
    }

    /// The refusal of an apply whose destination changed since its preview:
    /// it says so and asks for a new preview, and spells neither the URL,
    /// the collection nor the user.
    fn assert_destination_refusal(
        case: &CollectionCase,
        value: &serde_json::Value,
        is_error: bool,
    ) {
        let text = value.to_string();
        assert!(is_error, "{value}");
        assert!(
            text.contains("destination of 'srv_coll' changed since the preview")
                && text.contains("preview again"),
            "{value}"
        );
        for secret in [
            case.addr.to_string().as_str(),
            "team-a",
            "team-b",
            "coll-sentinel-user",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }

    /// Review on #1712 (comment 4883553151): a preview of `srv_coll` ran in
    /// the collection `/team-a`; only `options.basePath` is then edited to
    /// `/team-b`, where `orphan.txt` exists. Same profile id, host, login,
    /// start folder, method and paths: the apply with `delete_orphans` is
    /// refused because the destination changed, with no PUT, MOVE or
    /// DELETE, on a new connection and on a pooled one alike. A new preview
    /// of `/team-b` then admits the apply there.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_sync_apply_never_runs_in_a_collection_its_preview_did_not_show() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_sync_apply_never_runs_in_a_collection_its_preview_did_not_show",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let case = collection_case("", "/team-a").await;

        let (preview, preview_error) = sync_collection(&case, true).await;
        assert_collection_preview(&preview, preview_error);
        assert!(plan_deletes(&preview).is_empty(), "{preview}");
        assert!(
            DAV_SERVED
                .lock()
                .unwrap()
                .iter()
                .any(|(_, path, depth, _)| path == "/team-a/" && depth == "1"),
            "the preview listed /team-a: {:?}",
            DAV_SERVED.lock().unwrap()
        );

        // Only the base moves: the apply's new connection opens /team-b.
        save_collection_profile(&case, "", "/team-b");
        let (apply, apply_error) = sync_collection(&case, false).await;
        assert_destination_refusal(&case, &apply, apply_error);
        assert_eq!(collection_writes(), Vec::new());
        assert!(
            case.pool.status().await.is_empty(),
            "the refused connection was never pooled"
        );

        // Another caller pools a connection to /team-b; the apply's
        // admission then reuses it and is refused on that path too, before
        // any request. The entry stays pooled: the reuse path refused, not
        // a new connection.
        case.pool.get_provider("srv_coll").await.unwrap();
        assert_eq!(pooled_requests(&case).await, Some(1));
        let before = DAV_SERVED.lock().unwrap().len();
        let refused = admit_collection_apply(&case).await.unwrap_err();
        assert_destination_refusal(&case, &serde_json::json!(refused), true);
        assert_eq!(collection_writes(), Vec::new());
        assert_eq!(
            DAV_SERVED.lock().unwrap().len(),
            before,
            "no request at all"
        );
        assert_eq!(
            pooled_requests(&case).await,
            Some(1),
            "the pooled connection was kept and handed to no one"
        );

        // A preview of /team-b shows its orphan; the apply then runs there.
        let (preview, preview_error) = sync_collection(&case, true).await;
        assert_collection_preview(&preview, preview_error);
        assert!(
            plan_deletes(&preview)
                .iter()
                .any(|path| path == "orphan.txt"),
            "{preview}"
        );
        let (applied, _) = sync_collection(&case, false).await;
        assert!(!applied.to_string().contains("preview again"), "{applied}");
        let writes = collection_writes();
        assert!(
            !writes.is_empty() && writes.iter().all(|(_, path)| path.starts_with("/team-b/")),
            "the apply ran in /team-b: {writes:?}"
        );
        CredentialStore::clear_cache();
    }

    /// The positive controls of the destination check: an apply whose base
    /// is unchanged runs where its preview ran, on the pooled connection and
    /// on a new one; and an edit of `options.basePath` that the WebDAV
    /// builder ignores, because the host URL carries a path of its own, does
    /// not refuse the apply, which runs in the collection the host names.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_sync_apply_runs_where_its_preview_ran_whatever_an_ignored_base_says() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_sync_apply_runs_where_its_preview_ran_whatever_an_ignored_base_says",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let case = collection_case("", "/team-a").await;
        let admitted = |value: &serde_json::Value| !value.to_string().contains("preview again");

        // Unchanged base: the admission on a pooled connection, then the
        // handler's apply on a new one.
        let (preview, preview_error) = sync_collection(&case, true).await;
        assert_collection_preview(&preview, preview_error);
        case.pool.get_provider("srv_coll").await.unwrap();
        admit_collection_apply(&case)
            .await
            .expect("the pooled connection opens where the preview ran");
        assert_eq!(
            pooled_requests(&case).await,
            Some(2),
            "the admission reused the pooled connection"
        );
        case.pool.close_one("srv_coll").await;
        DAV_SERVED.lock().unwrap().clear();
        let (fresh, _) = sync_collection(&case, false).await;
        assert!(admitted(&fresh), "{fresh}");
        let writes = collection_writes();
        assert!(
            !writes.is_empty() && writes.iter().all(|(_, path)| path.starts_with("/team-a/")),
            "the new connection's apply ran in /team-a: {writes:?}"
        );

        // The host names /team-a itself: its base is ignored by the builder,
        // so an edit of the base alone moves nothing.
        case.pool.close_one("srv_coll").await;
        save_collection_profile(&case, "/team-a", "/team-a");
        let (preview, preview_error) = sync_collection(&case, true).await;
        assert_collection_preview(&preview, preview_error);
        save_collection_profile(&case, "/team-a", "/team-b");
        DAV_SERVED.lock().unwrap().clear();
        let (ignored, _) = sync_collection(&case, false).await;
        assert!(admitted(&ignored), "{ignored}");
        let writes = collection_writes();
        assert!(
            !writes.is_empty() && writes.iter().all(|(_, path)| path.starts_with("/team-a/")),
            "the apply ran in the collection the host names: {writes:?}"
        );
        CredentialStore::clear_cache();
    }

    /// The DAV multistatus a `Depth: 0` PROPFIND gets for a file.
    fn dav_file_doc(href: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:"><d:response><d:href>{href}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>5</d:getcontentlength><d:getlastmodified>Mon, 27 May 2026 08:50:22 GMT</d:getlastmodified><d:getcontenttype>text/plain</d:getcontenttype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#
        )
    }

    /// Script `collection` (no trailing slash) as a real folder, asked with
    /// or without its slash, listing `children` as `(name, is_dir)`.
    fn script_folder(script: &mut DavScript, collection: &str, children: &[(&str, bool)]) {
        for path in [collection.to_string(), format!("{collection}/")] {
            script.insert(
                (path.clone(), "0".to_string()),
                (207, dav_collection_doc(&path)),
            );
        }
        let listed = format!("{collection}/");
        script.insert(
            (listed.clone(), "1".to_string()),
            (207, dav_listing_doc(&listed, children)),
        );
    }

    /// [`collection_case`] on a script of the test's own: the same temp
    /// vault, account and local folder, `srv_coll` saved with `base` as its
    /// `options.basePath` on a host without a path.
    async fn serving_case(base: &str, script: DavScript) -> CollectionCase {
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::set_var("HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic collection master").unwrap();
        CredentialStore::unlock_with_master("synthetic collection master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let addr = serve_dav_script(script).await;
        crate::user_partitions::store_credential_for_user(
            &store,
            user,
            "server_srv_coll",
            "server",
            "fixture-secret",
        )
        .unwrap();
        let case = CollectionCase {
            pool: std::sync::Arc::new(ConnectionPool::new(2, std::time::Duration::from_secs(60))),
            limiter: crate::mcp::security::RateLimiter::new(),
            local: tempfile::TempDir::new().unwrap(),
            addr,
            user,
            _config: dir,
        };
        std::fs::write(case.local.path().join("kept.txt"), b"local").unwrap();
        save_collection_profile(&case, "", base);
        case
    }

    /// [`sync_collection`] of `remote_dir` instead of the root.
    async fn sync_collection_at(
        case: &CollectionCase,
        remote_dir: &str,
        dry_run: bool,
    ) -> (serde_json::Value, bool) {
        crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &serde_json::json!({
                "server": "srv_coll",
                "local_dir": case.local.path().to_string_lossy(),
                "remote_dir": remote_dir,
                "direction": "upload",
                "delete_orphans": true,
                "dry_run": dry_run,
            }),
            &case.pool,
            &case.limiter,
            None,
        )
        .await
    }

    /// `srv_coll` saved with a crypt overlay anchored at `scope` (the
    /// password comes from `AEROFTP_CRYPT_OVERLAY_PASSWORD`).
    fn save_overlay_profile(addr: std::net::SocketAddr, user: i64, scope: &str) {
        let store = CredentialStore::from_cache().unwrap();
        let profile = serde_json::json!({
            "id": "srv_coll",
            "name": "collections",
            "protocol": "webdav",
            "host": format!("http://{addr}"),
            "username": "coll-sentinel-user",
            "initialPath": "/",
            "options": {"basePath": "/team-a"},
            "aeroCryptOverlay": {"enabled": true, "kind": "aerocrypt", "remoteScope": scope},
        });
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
            .unwrap();
    }

    /// Round 2 of review on #1712 (thread 4905319306): a host without a path
    /// with `basePath` `/item` opens the address `/item`, which a server can
    /// answer as a file, and `/item/` opens the folder. The destination
    /// digest ignores that slash, so the preview also records the mode the
    /// connect's discovery found, and the apply is admitted on it, right
    /// after the discovery and before anything is pooled or written, in both
    /// directions. Two folders one slash apart stay one destination.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_webdav_address_serving_a_file_and_a_folder_is_not_one_destination() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_webdav_address_serving_a_file_and_a_folder_is_not_one_destination",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = DavScript::new();
        // One server, two resources: a folder at `/item/`, and a file at
        // `/item` (the scripted answer replaces the folder's for that spelling).
        script_folder(&mut script, "/item", &[]);
        script.insert(
            ("/item".to_string(), "0".to_string()),
            (207, dav_file_doc("/item")),
        );
        script_folder(&mut script, "/dir", &[]);
        let case = serving_case("/item/", script).await;
        let local_dir = case.local.path().to_string_lossy().into_owned();
        let refused_as_another_resource = |error: &str| {
            assert!(
                error.contains("another kind of resource") && error.contains("preview again"),
                "{error}"
            );
        };

        // A preview of the folder; the base is then edited to the file's
        // spelling: refused after the discovery, nothing written, nothing
        // pooled.
        let (preview, is_error) = sync_collection(&case, true).await;
        assert_collection_preview(&preview, is_error);
        save_collection_profile(&case, "", "/item");
        let refused = admit_collection_apply(&case).await.unwrap_err();
        refused_as_another_resource(&refused);
        assert_eq!(collection_writes(), Vec::new());
        assert!(case.pool.status().await.is_empty());

        // The other direction: a preview that ran as the file, then the
        // folder's spelling.
        let (_, file) = case
            .pool
            .get_provider_opened("srv_coll", None)
            .await
            .unwrap();
        assert_eq!(file.shape.served, Served::File);
        let scanned = crate::mcp::tools::preview_local_key_in_test(&local_dir);
        crate::mcp::tools::record_sync_preview_in_test(&scanned, &local_dir, "/", &file).unwrap();
        // The file connection is pooled and reports the mode it was opened
        // with; the unchanged address is admitted.
        let hot = admit_collection_apply(&case).await.unwrap();
        assert_eq!(hot.shape.served, Served::File);
        assert_eq!(pooled_requests(&case).await, Some(2));
        case.pool.close_one("srv_coll").await;
        save_collection_profile(&case, "", "/item/");
        let refused = admit_collection_apply(&case).await.unwrap_err();
        refused_as_another_resource(&refused);
        assert_eq!(collection_writes(), Vec::new());
        assert!(case.pool.status().await.is_empty());

        // Control: two confirmed folders one slash apart are one destination.
        save_collection_profile(&case, "", "/dir/");
        let (preview, is_error) = sync_collection(&case, true).await;
        assert_collection_preview(&preview, is_error);
        save_collection_profile(&case, "", "/dir");
        let admitted = admit_collection_apply(&case)
            .await
            .expect("folder and folder, one slash apart");
        assert_eq!(admitted.shape.served, Served::Directory);
        CredentialStore::clear_cache();
    }

    /// Round 2 of review on #1712 (thread 4905323491): a preview of
    /// `/a/b` on the collection `/team-a`, the base then edited to
    /// `/team-b`, a new connection: the apply of any other spelling of the
    /// folder (`/a/./b`, `/a//b`, `a/b/`) is refused by that one preview,
    /// with no request but the connect's, where its own key used to find no
    /// record and the apply ran in B. The unchanged collection still applies
    /// on a spelling with a dot.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_sync_apply_on_another_spelling_of_the_folder_is_bound_to_its_preview() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_sync_apply_on_another_spelling_of_the_folder_is_bound_to_its_preview",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = DavScript::new();
        for team in ["/team-a", "/team-b"] {
            let orphans: &[(&str, bool)] = if team == "/team-b" {
                &[("orphan.txt", false)]
            } else {
                &[]
            };
            script_folder(&mut script, team, &[("a", true)]);
            script_folder(&mut script, &format!("{team}/a"), &[("b", true)]);
            script_folder(&mut script, &format!("{team}/a/b"), orphans);
        }
        let case = serving_case("/team-a", script).await;

        let (preview, is_error) = sync_collection_at(&case, "/a/b", true).await;
        assert_collection_preview(&preview, is_error);
        save_collection_profile(&case, "", "/team-b");
        for spelled in ["/a/./b", "/a//b", "/a/b", "a/b/", "//a/b"] {
            let (apply, is_error) = sync_collection_at(&case, spelled, false).await;
            assert_destination_refusal(&case, &apply, is_error);
            assert_eq!(collection_writes(), Vec::new(), "{spelled}");
            assert!(case.pool.status().await.is_empty(), "{spelled}");
        }
        // Control: the collection the preview showed applies on a spelling
        // of the same folder with a dot.
        save_collection_profile(&case, "", "/team-a");
        let (applied, _) = sync_collection_at(&case, "/a/./b", false).await;
        assert!(!applied.to_string().contains("preview again"), "{applied}");
        CredentialStore::clear_cache();
    }

    /// Round 2 of review on #1712 (thread 4905323486): the overlay step of
    /// an admitted connection finds, in the profile it reads and builds its
    /// parameters from, the binding the admission's destination digest
    /// carried. A scope, an enabled flag or an overlay that moved since is
    /// refused there, before any unlock, and never answered with the new
    /// parameters; an unchanged binding is read as before.
    #[test]
    fn the_overlay_step_reads_the_binding_the_connection_was_admitted_with() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::the_overlay_step_reads_the_binding_the_connection_was_admitted_with",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        let previous_password = std::env::var_os("AEROFTP_CRYPT_OVERLAY_PASSWORD");
        std::env::set_var(
            "AEROFTP_CRYPT_OVERLAY_PASSWORD",
            "synthetic overlay password",
        );
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic admitted master").unwrap();
        CredentialStore::unlock_with_master("synthetic admitted master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let profile = |overlay: Option<(&str, bool)>| {
            let mut profile = serde_json::json!({
                "id": "srv_bound", "name": "srv_bound", "protocol": "webdav",
                "host": "https://a.example/dav", "username": "a", "initialPath": "/",
            });
            if let Some((scope, enabled)) = overlay {
                profile["aeroCryptOverlay"] = serde_json::json!({
                    "enabled": enabled, "kind": "aerocrypt", "remoteScope": scope,
                });
            }
            profile
        };
        let save = |profile: serde_json::Value| {
            crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
                .unwrap();
        };
        let binding = crate::ai_core::credential_provider::overlay_binding;

        let admitted_profile = profile(Some(("/vault-a", true)));
        save(admitted_profile.clone());
        let admitted = binding(&admitted_profile);
        assert!(!admitted.is_null());
        // Unchanged: read, with the parameters of that very profile.
        let (params, ..) = overlay_secrets_admitted("srv_bound", Some(user), &admitted)
            .unwrap()
            .expect("the bound overlay");
        assert_eq!(
            params.remote_scope,
            crate::crypt_overlay_provider::profile_overlay_scope(&admitted_profile)
        );
        // Moved while the connection was made: scope, enabled, removed.
        for moved in [
            profile(Some(("/vault-b", true))),
            profile(Some(("/vault-a", false))),
            profile(None),
        ] {
            save(moved);
            let refused = overlay_secrets_admitted("srv_bound", Some(user), &admitted)
                .err()
                .expect("a moved binding must be refused");
            assert!(
                refused.contains("changed while the connection was made"),
                "{refused}"
            );
            assert!(!refused.contains("vault-"), "{refused}");
        }
        // An overlay added since an admission that had none.
        save(admitted_profile.clone());
        let refused = overlay_secrets_admitted("srv_bound", Some(user), &serde_json::Value::Null)
            .err()
            .expect("an overlay added since must be refused");
        assert!(
            refused.contains("changed while the connection was made"),
            "{refused}"
        );
        // The unbound read (check_tree, the GUI parity readers) is as it was.
        assert!(matches!(
            overlay_secrets_under("srv_bound", Some(user)),
            Ok(Some(_))
        ));
        match previous_password {
            Some(value) => std::env::set_var("AEROFTP_CRYPT_OVERLAY_PASSWORD", value),
            None => std::env::remove_var("AEROFTP_CRYPT_OVERLAY_PASSWORD"),
        }
        CredentialStore::clear_cache();
    }

    thread_local! {
        static AFTER_CONNECT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// The barrier right after a new connection's connect and discovery,
    /// before its overlay step reads the profile.
    pub(super) fn after_the_connect() {
        if let Some(hook) = AFTER_CONNECT.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
    }

    /// Round 2 of review on #1712 (thread 4905323486): the profile's overlay
    /// scope moves from `/vault-a` to `/vault-b` while a connection is made
    /// (the saved profile is rewritten right after the connect). The scope
    /// the connection was admitted with is A, so the overlay step refuses
    /// before it unlocks anything: no request but the connect's reached the
    /// server, no write, nothing pooled. The same connection without the
    /// move gets past that check.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_overlay_scope_moved_while_connecting_is_refused_before_any_write() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_overlay_scope_moved_while_connecting_is_refused_before_any_write",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let previous_password = std::env::var_os("AEROFTP_CRYPT_OVERLAY_PASSWORD");
        std::env::set_var(
            "AEROFTP_CRYPT_OVERLAY_PASSWORD",
            "synthetic overlay password",
        );
        let mut script = DavScript::new();
        script_folder(&mut script, "/team-a", &[]);
        let case = serving_case("/team-a", script).await;
        let (addr, user) = (case.addr, case.user);
        save_overlay_profile(addr, user, "/vault-a");

        AFTER_CONNECT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                save_overlay_profile(addr, user, "/vault-b");
            }));
        });
        let before = DAV_SERVED.lock().unwrap().len();
        let error = case
            .pool
            .get_provider("srv_coll")
            .await
            .err()
            .expect("the moved overlay must refuse the connection");
        assert!(
            error.contains("changed while the connection was made"),
            "{error}"
        );
        assert_eq!(collection_writes(), Vec::new());
        assert!(case.pool.status().await.is_empty());
        assert!(
            DAV_SERVED.lock().unwrap()[before..]
                .iter()
                .all(|(method, path, ..)| method == "PROPFIND" && !path.contains("vault")),
            "only the connect's own requests: {:?}",
            DAV_SERVED.lock().unwrap()
        );

        // Control: the binding the connection was admitted with is the one
        // read, so the move check is not what stops this connection.
        save_overlay_profile(addr, user, "/vault-a");
        if let Err(error) = case.pool.get_provider("srv_coll").await {
            assert!(
                !error.contains("changed while the connection was made"),
                "{error}"
            );
        }
        match previous_password {
            Some(value) => std::env::set_var("AEROFTP_CRYPT_OVERLAY_PASSWORD", value),
            None => std::env::remove_var("AEROFTP_CRYPT_OVERLAY_PASSWORD"),
        }
        CredentialStore::clear_cache();
    }

    /// Round 2 of review on #1712 (thread 4905323486): a provider that
    /// `profile_auth` builds has no `ProviderConfig`, and its destination
    /// was the options digest alone, so a moved overlay scope between a
    /// preview and a new connection passed. It is bound to the overlay
    /// exactly as the factory path binds it, and the binding is carried for
    /// the overlay step.
    #[test]
    fn a_profile_auth_connection_carries_the_overlay_binding_in_its_destination() {
        use crate::ai_core::credential_provider::{overlay_binding, profile_destination};
        let profile = |scope: &str| {
            serde_json::json!({
                "id": "srv_gh", "name": "gh", "protocol": "github", "username": "u",
                "options": {"mode": "authorize"},
                "aeroCryptOverlay": {"enabled": true, "kind": "aerocrypt", "remoteScope": scope},
            })
        };
        let a = profile_auth_target(&profile("/vault-a"), "u");
        let b = profile_auth_target(&profile("/vault-b"), "u");
        assert_ne!(a.destination, b.destination);
        assert_ne!(a.overlay, b.overlay);
        assert_eq!(a.overlay, overlay_binding(&profile("/vault-a")));
        assert_eq!(
            a.destination,
            profile_auth_target(&profile("/vault-a"), "u").destination
        );
        assert_eq!(a.literal_destination, a.destination);
        let plain = serde_json::json!({
            "id": "srv_gh", "name": "gh", "protocol": "github", "username": "u",
            "options": {"mode": "authorize"},
        });
        let target = profile_auth_target(&plain, "u");
        assert!(target.overlay.is_null());
        assert_eq!(target.destination, profile_destination(&plain));
        assert_eq!(target.login, VaultLogin(Some("u".to_string())));
    }

    /// Fixture for the preview-record tests below: a temp vault whose DAV
    /// profile's probe is inconclusive (the real `dav` folder answers 500),
    /// so the saved answer selects the root. Tests can block or fail the
    /// moved folder's listing. The local folder holds only `kept.txt`.
    struct SyncPreviewCase {
        pool: std::sync::Arc<ConnectionPool>,
        limiter: crate::mcp::security::RateLimiter,
        local: tempfile::TempDir,
        script: std::sync::Arc<std::sync::Mutex<DavScript>>,
        _config: tempfile::TempDir,
    }

    async fn sync_preview_case() -> SyncPreviewCase {
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic sync preview master").unwrap();
        CredentialStore::unlock_with_master("synthetic sync preview master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert((path.to_string(), "0".to_string()), (500, String::new()));
        }
        script.insert(
            ("/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/", &[("dav", true)])),
        );
        script.insert(
            ("/dav/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/dav/", &[("orphan.txt", false)])),
        );
        let script = std::sync::Arc::new(std::sync::Mutex::new(script));
        let addr = serve_dav_shared(script.clone()).await;
        let mut profile = jgyun_dav_profile(None);
        profile["host"] = serde_json::json!(format!("http://{addr}/dav"));
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
            .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            user,
            "server_srv_dav",
            "server",
            "fixture-secret",
        )
        .unwrap();
        let local = tempfile::TempDir::new().unwrap();
        std::fs::write(local.path().join("kept.txt"), b"local").unwrap();
        // The sync local-path policy resolves HOME; the isolated child
        // inherits whatever HOME the parallel parent run happens to hold,
        // which may name a deleted temp folder. Point it at this fixture's
        // own existing folder.
        std::env::set_var("HOME", dir.path());
        SyncPreviewCase {
            pool: std::sync::Arc::new(ConnectionPool::new(2, std::time::Duration::from_secs(60))),
            limiter: crate::mcp::security::RateLimiter::new(),
            local,
            script,
            _config: dir,
        }
    }

    fn sync_preview_args(case: &SyncPreviewCase, dry_run: bool) -> serde_json::Value {
        serde_json::json!({
            "server": "srv_dav",
            "local_dir": case.local.path().to_string_lossy(),
            "remote_dir": "/",
            "direction": "upload",
            "delete_orphans": true,
            "dry_run": dry_run,
        })
    }

    async fn run_sync_preview_case(
        case: &SyncPreviewCase,
        dry_run: bool,
    ) -> (serde_json::Value, bool) {
        crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync_preview_args(case, dry_run),
            &case.pool,
            &case.limiter,
            None,
        )
        .await
    }

    /// Commit the other connection's answer before opening the replacement.
    /// Keep discovery inconclusive so no write races the test's record deadline.
    fn save_present_before_preview() {
        let store = CredentialStore::from_cache().unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .unwrap()
            .id;
        let profiles =
            crate::user_partitions::cli_list_server_profiles_for_user(&store, user).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(
            crate::jianguoyun_dav_folder::record(&store, Some(user), &profiles[0], true),
            Ok(crate::jianguoyun_dav_folder::Recorded::Written)
        );
    }

    fn dav_writes() -> usize {
        DAV_SERVED
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, ..)| method != "PROPFIND")
            .count()
    }

    #[tokio::test]
    async fn a_timed_out_preview_keeps_the_record_of_the_completed_one() {
        if crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_timed_out_preview_keeps_the_record_of_the_completed_one",
        ) {
            check_unusable_replacement(true).await;
        }
    }

    #[tokio::test]
    async fn a_failed_preview_keeps_the_record_of_the_completed_one() {
        if crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_failed_preview_keeps_the_record_of_the_completed_one",
        ) {
            check_unusable_replacement(false).await;
        }
    }

    /// Neither cancellation during the first listing nor an HTTP error may
    /// authorize an apply in a folder the last completed plan did not show.
    #[allow(clippy::await_holding_lock)]
    async fn check_unusable_replacement(timeout: bool) {
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let case = sync_preview_case().await;
        let (preview, preview_error) = run_sync_preview_case(&case, true).await;
        assert!(!preview_error, "{preview}");
        assert_eq!(
            preview["errors"].as_array().map(Vec::len),
            Some(0),
            "{preview}"
        );
        save_present_before_preview();
        let status = if timeout { 0 } else { 500 };
        case.script.lock().unwrap().insert(
            ("/dav/dav/".to_string(), "1".to_string()),
            (status, String::new()),
        );
        let before = dav_writes();
        if timeout {
            // Start the deadline only after PROPFIND Depth 1 reached the
            // server. Slow vault reads or CI scheduling cannot fake a timeout.
            let replacement = run_sync_preview_case(&case, true);
            tokio::pin!(replacement);
            tokio::select! {
                result = &mut replacement => panic!("unexpected completed listing: {result:?}"),
                signal = tokio::time::timeout(std::time::Duration::from_secs(10), LISTING_BLOCKED.notified()) =>
                    signal.expect("replacement never listed the moved folder"),
            }
            assert!(tokio::time::timeout(std::time::Duration::ZERO, replacement)
                .await
                .is_err());
        } else {
            let (replacement, _) = run_sync_preview_case(&case, true).await;
            assert!(
                replacement["errors"]
                    .as_array()
                    .is_some_and(|errors| !errors.is_empty())
                    || replacement["unseen_paths_total"].as_u64().unwrap_or(0) > 0,
                "{replacement}"
            );
        }
        assert!(DAV_SERVED
            .lock()
            .unwrap()
            .iter()
            .any(|(method, path, depth, code)| method == "PROPFIND"
                && path == "/dav/dav/"
                && depth == "1"
                && *code == status));
        // Let an incorrectly admitted apply make observable progress.
        case.script.lock().unwrap().insert(
            ("/dav/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/dav/", &[("orphan.txt", false)])),
        );
        let (apply, apply_error) = run_sync_preview_case(&case, false).await;
        // Refused by the preview record itself (the completed root preview
        // still stands), not by this connect moving the folder.
        assert!(
            apply_error
                && apply
                    .to_string()
                    .contains("The preview of this sync ran with"),
            "{apply}"
        );
        assert!(
            !apply.to_string().contains("while this call connected"),
            "{apply}"
        );
        assert_eq!(dav_writes(), before, "{:?}", DAV_SERVED.lock().unwrap());
        CredentialStore::clear_cache();
    }

    #[tokio::test]
    async fn a_preview_dropped_after_its_scan_keeps_the_record_of_the_completed_one() {
        if crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_preview_dropped_after_its_scan_keeps_the_record_of_the_completed_one",
        ) {
            check_preview_dropped_after_its_scan(false).await;
        }
    }

    #[tokio::test]
    async fn a_preview_dropped_after_its_scan_keeps_the_stale_mark() {
        if crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_preview_dropped_after_its_scan_keeps_the_stale_mark",
        ) {
            check_preview_dropped_after_its_scan(true).await;
        }
    }

    /// Review on #1712 (comment 4893376656): a replacement preview whose scan
    /// of the moved folder completed, but whose call the MCP timeout drops at
    /// its final pool invalidate (the pool map is held there), never reached
    /// the caller. It must leave the completed preview's record, and a stale
    /// mark when one stands, exactly as they were: the apply that follows is
    /// refused with no write. Once a replacement completes and answers, its
    /// plan shows `orphan.txt` and the apply runs.
    #[allow(clippy::await_holding_lock)]
    async fn check_preview_dropped_after_its_scan(stale: bool) {
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let case = sync_preview_case().await;
        let (preview, preview_error) = run_sync_preview_case(&case, true).await;
        assert!(!preview_error, "{preview}");
        assert_eq!(
            preview["preview_applicable"],
            serde_json::json!(true),
            "{preview}"
        );
        let local_dir = case.local.path().to_string_lossy().to_string();
        if stale {
            // A later preview of these arguments whose local folder moved
            // during its scan: the request is marked stale.
            let store = CredentialStore::from_cache().unwrap();
            let user = crate::user_partitions::cli_get_active_user(&store)
                .unwrap()
                .unwrap()
                .id;
            let saved = crate::user_partitions::cli_list_server_profiles_for_user(&store, user)
                .unwrap()
                .into_iter()
                .find(|p| p["id"] == "srv_dav")
                .unwrap();
            let at_root = OpenedAt {
                shape: Default::default(),
                profile_id: "srv_dav".to_string(),
                start_folder: "/".to_string(),
                moved_by_this_connect: false,
                endpoint: crate::jianguoyun_dav_folder::endpoint_of(&saved).0,
                login: VaultLogin(Some("a@b.c".to_string())),
                anonymous: false,
                destination: String::new(),
            };
            assert!(crate::mcp::tools::record_sync_preview_in_test(
                "a folder the scan no longer resolves to",
                &local_dir,
                "/",
                &at_root,
            )
            .is_err());
        }
        save_present_before_preview();
        let refusal = if stale {
            "No completed preview of this sync is on record"
        } else {
            "The preview of this sync ran with"
        };

        let arrived = std::sync::Arc::new(tokio::sync::Notify::new());
        let proceed = std::sync::Arc::new(tokio::sync::Notify::new());
        *crate::mcp::tools::BEFORE_EXIT_INVALIDATE.lock().unwrap() =
            Some(("srv_dav".to_string(), arrived.clone(), proceed.clone()));
        let before = dav_writes();
        let mut replacement = Box::pin(run_sync_preview_case(&case, true));
        tokio::select! {
            result = &mut replacement => panic!("the replacement answered before its final invalidate: {result:?}"),
            signal = tokio::time::timeout(std::time::Duration::from_secs(10), arrived.notified()) =>
                signal.expect("the replacement never finished its scan"),
        }
        // Its scan of the moved folder completed and showed the orphan.
        assert!(DAV_SERVED
            .lock()
            .unwrap()
            .iter()
            .any(|(method, path, depth, code)| method == "PROPFIND"
                && path == "/dav/dav/"
                && depth == "1"
                && *code == 207));
        // Hold the pool map, release the call into its final invalidate,
        // and let the timeout drop it there, as the MCP server does.
        let held = case.pool.connections.lock().await;
        proceed.notify_one();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut replacement)
                .await
                .is_err(),
            "the final invalidate waits on the held pool map"
        );
        drop(replacement);
        drop(held);

        let (apply, apply_error) = run_sync_preview_case(&case, false).await;
        assert!(
            apply_error && apply.to_string().contains(refusal),
            "{apply}"
        );
        assert!(
            !apply.to_string().contains("while this call connected"),
            "{apply}"
        );
        assert_eq!(dav_writes(), before, "{:?}", DAV_SERVED.lock().unwrap());

        // Control: a replacement that answers publishes its plan, and the
        // apply runs on the moved folder.
        let (replacement, replacement_error) = run_sync_preview_case(&case, true).await;
        assert!(!replacement_error, "{replacement}");
        assert_eq!(
            replacement["preview_applicable"],
            serde_json::json!(true),
            "{replacement}"
        );
        assert!(
            replacement["plan_by_op"]["delete"]
                .as_array()
                .is_some_and(|entries| entries
                    .iter()
                    .any(|entry| entry["path"] == serde_json::json!("orphan.txt"))),
            "{replacement}"
        );
        let (apply, _) = run_sync_preview_case(&case, false).await;
        assert!(!apply.to_string().contains("preview again"), "{apply}");
        assert!(
            dav_writes() > before,
            "the apply ran on the moved folder: {:?}",
            DAV_SERVED.lock().unwrap()
        );
        CredentialStore::clear_cache();
    }

    /// Control for `a_timed_out_preview_keeps_the_record_of_the_completed_one`:
    /// when the replacement dry run against the moved folder completes, its
    /// record replaces the root one and the apply runs on `/dav/`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_completed_replacement_preview_permits_the_apply() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_completed_replacement_preview_permits_the_apply",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let case = sync_preview_case().await;
        let (preview, preview_error) = run_sync_preview_case(&case, true).await;
        assert!(!preview_error, "{preview}");
        assert_eq!(
            preview["errors"].as_array().map(Vec::len),
            Some(0),
            "{preview}"
        );
        save_present_before_preview();
        let (replacement, replacement_error) = run_sync_preview_case(&case, true).await;
        assert!(!replacement_error, "{replacement}");
        assert_eq!(
            replacement["errors"].as_array().map(Vec::len),
            Some(0),
            "{replacement}"
        );
        assert!(
            replacement["plan_by_op"]["delete"]
                .as_array()
                .map(|entries| entries
                    .iter()
                    .any(|entry| entry["path"] == serde_json::json!("orphan.txt")))
                .unwrap_or(false),
            "{replacement}"
        );
        let before = dav_writes();
        let (apply, _) = run_sync_preview_case(&case, false).await;
        assert!(!apply.to_string().contains("preview again"), "{apply}");
        assert!(
            dav_writes() > before,
            "the apply ran on the moved folder: {:?}",
            DAV_SERVED.lock().unwrap()
        );
        CredentialStore::clear_cache();
    }

    /// Review on #1712 (comment 4899232727), end to end: an authenticated
    /// preview at `/` does not authorize an apply on the anonymous view of
    /// the same folder. The profile switched to `anonymous` opens the same
    /// endpoint and the same start folder with `moved_by_this_connect`
    /// false, yet the apply is refused, because the preview's record names
    /// the authenticated identity and an anonymous session can see another
    /// tree. Switching the profile back lets the apply run.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_anonymous_view_of_the_same_folder_is_another_preview_identity() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_anonymous_view_of_the_same_folder_is_another_preview_identity",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let case = sync_preview_case().await;
        let (preview, preview_error) = run_sync_preview_case(&case, true).await;
        assert!(!preview_error, "{preview}");
        assert_eq!(
            preview["preview_applicable"],
            serde_json::json!(true),
            "{preview}"
        );

        let store = CredentialStore::from_cache().unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .unwrap()
            .id;
        let original = crate::user_partitions::cli_list_server_profiles_for_user(&store, user)
            .unwrap()
            .into_iter()
            .find(|p| p["id"] == "srv_dav")
            .unwrap();
        let edit = |profile: serde_json::Value| {
            crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
                .unwrap();
        };

        // The same profile connects anonymously: same endpoint, same start
        // folder `/`, no move by the apply's own connect.
        let mut anonymous = original.clone();
        anonymous["options"] = serde_json::json!({ "anonymous": "true" });
        edit(anonymous);
        let before = dav_writes();
        let (apply, apply_error) = run_sync_preview_case(&case, false).await;
        assert!(apply_error, "{apply}");
        assert!(
            apply.to_string().contains("another tree")
                && apply.to_string().contains("preview again"),
            "{apply}"
        );
        assert!(
            apply.to_string().contains("anonymous") && apply.to_string().contains("authenticated"),
            "the refusal names the authentication mode: {apply}"
        );
        assert!(
            !apply.to_string().contains("while this call connected"),
            "the refusal is the identity, not the apply's own connect: {apply}"
        );
        assert_eq!(
            dav_writes(),
            before,
            "nothing was synced: {:?}",
            DAV_SERVED.lock().unwrap()
        );

        // Another login on the same endpoint at the same folder: the profile
        // is back as it was, but the stored credential now logs in as another
        // user. The provider authenticates as that user, so the preview's
        // tree is not this one: refused, nothing written, and the refusal
        // names neither user (review on #1712, 4899232727).
        edit(original.clone());
        let store_credential = |secret: &str| {
            crate::user_partitions::store_credential_for_user(
                &store,
                user,
                "server_srv_dav",
                "server",
                secret,
            )
            .unwrap();
        };
        store_credential(
            &serde_json::json!({ "username": "bob-sentinel-login", "password": "fixture-secret" })
                .to_string(),
        );
        let before = dav_writes();
        let (apply, apply_error) = run_sync_preview_case(&case, false).await;
        assert!(apply_error, "{apply}");
        assert!(
            apply.to_string().contains("another login"),
            "the refusal names the login change: {apply}"
        );
        assert!(!apply.to_string().contains("sentinel-login"), "{apply}");
        assert_eq!(
            dav_writes(),
            before,
            "nothing was synced as the other login: {:?}",
            DAV_SERVED.lock().unwrap()
        );
        store_credential("fixture-secret");

        // Control: the profile and its login back, the unchanged identity
        // applies.
        edit(original);
        let before = dav_writes();
        let (applied, _) = run_sync_preview_case(&case, false).await;
        assert!(!applied.to_string().contains("preview again"), "{applied}");
        assert!(
            dav_writes() > before,
            "the control apply ran: {:?}",
            DAV_SERVED.lock().unwrap()
        );
        CredentialStore::clear_cache();
    }

    /// Review on #1712 (comment 4900507431), with the apply through the real
    /// `aeroftp_sync_tree` handler: a replacement preview clears the stale
    /// mark of its arguments and publishes its record under one hold of the
    /// preview map, so an apply that arrives in between waits for the record.
    /// L/child is previewed while L moves from A to B (its arguments are
    /// marked stale), then L points at C, whose folder has no record. The
    /// replacement preview of L/child at `/dav/` (C/child) stops between
    /// clearing the mark and inserting its record; an apply of L/child, whose
    /// connection opens the account root `/`, reaches the preview map lock
    /// meanwhile. It does not finish while the publisher holds the map, and
    /// once the record is in it is refused by that record, the other root,
    /// with nothing written. Were the map released between the two steps,
    /// the apply would find neither the mark nor a record of C/child and run.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::await_holding_lock)]
    async fn an_apply_during_a_replacement_publication_waits_for_its_record() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_apply_during_a_replacement_publication_waits_for_its_record",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        // The probe of the real `dav` folder stays inconclusive: every
        // connection of the handler opens the account root `/`.
        let case = sync_preview_case().await;
        let root = tempfile::TempDir::new().unwrap();
        for side in ["A/child", "B/child", "C/child"] {
            std::fs::create_dir_all(root.path().join(side)).unwrap();
            std::fs::write(root.path().join(side).join("kept.txt"), b"local").unwrap();
        }
        let link = root.path().join("L");
        let point_link_at = |target: &str| {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(root.path().join(target), &link).unwrap();
        };
        point_link_at("A");
        let through_link = link.join("child").to_string_lossy().into_owned();
        let c_child = root.path().join("C/child").to_string_lossy().into_owned();
        let pool = case.pool.clone();
        let limiter = std::sync::Arc::new(crate::mcp::security::RateLimiter::new());
        let sync = |dry_run: bool| {
            serde_json::json!({
                "server": "srv_dav",
                "local_dir": through_link,
                "remote_dir": "/",
                "direction": "upload",
                "delete_orphans": true,
                "dry_run": dry_run,
            })
        };
        let recorded =
            |local: &str| crate::mcp::tools::recorded_preview_start("srv_dav", local, "/");

        // L/child is previewed while L moves from A to B: its arguments are
        // marked stale.
        let (retarget_link, retarget_to) = (link.clone(), root.path().join("B"));
        *crate::mcp::tools::AFTER_SYNC_FINISHED.lock().unwrap() = Some(Box::new(move || {
            std::fs::remove_file(&retarget_link).unwrap();
            std::os::unix::fs::symlink(&retarget_to, &retarget_link).unwrap();
        }));
        let (value, is_error) = crate::mcp::tools::execute_tool(
            "aeroftp_sync_tree",
            &sync(true),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(!is_error, "{value}");
        assert_eq!(
            value["preview_applicable"],
            serde_json::json!(false),
            "{value}"
        );
        // L now points at C: no record of C/child, only the stale mark of
        // the arguments.
        point_link_at("C");
        assert_eq!(recorded(&c_child), None);

        // The replacement preview of L/child records `/dav/`, another root
        // than the one the apply's connection opens.
        let store = CredentialStore::from_cache().unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .unwrap()
            .id;
        let saved = crate::user_partitions::cli_list_server_profiles_for_user(&store, user)
            .unwrap()
            .into_iter()
            .find(|p| p["id"] == "srv_dav")
            .unwrap();
        let replacement = OpenedAt {
            shape: Default::default(),
            profile_id: "srv_dav".to_string(),
            start_folder: "/dav/".to_string(),
            moved_by_this_connect: false,
            endpoint: crate::jianguoyun_dav_folder::endpoint_of(&saved).0,
            login: VaultLogin(Some("a@b.c".to_string())),
            anonymous: false,
            destination: String::new(),
        };

        let before = dav_writes();
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let apply_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let early_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (apply_out, early_out) = (apply_slot.clone(), early_slot.clone());
        let (apply_pool, apply_limiter, apply_args) = (pool.clone(), limiter.clone(), sync(false));
        let runtime = tokio::runtime::Handle::current();
        *crate::mcp::tools::BETWEEN_STALE_MARK_AND_RECORD
            .lock()
            .unwrap() = Some((
            "srv_dav".to_string(),
            Box::new(move || {
                // The publisher holds the preview map here, the stale mark
                // already cleared and the record not yet in.
                *crate::mcp::tools::BEFORE_PREVIEW_MAP_LOCK.lock().unwrap() = Some((
                    "srv_dav".to_string(),
                    Box::new(move || {
                        let _ = arrived_tx.send(());
                    }),
                ));
                let apply = runtime.spawn(async move {
                    let result = crate::mcp::tools::execute_tool(
                        "aeroftp_sync_tree",
                        &apply_args,
                        &apply_pool,
                        &apply_limiter,
                        None,
                    )
                    .await;
                    let _ = done_tx.send(());
                    result
                });
                arrived_rx
                    .recv_timeout(std::time::Duration::from_secs(20))
                    .expect("the apply never reached the preview map lock");
                // Held at the lock: it cannot finish while the map is held.
                *early_out.lock().unwrap() = Some(
                    done_rx
                        .recv_timeout(std::time::Duration::from_millis(500))
                        .is_ok(),
                );
                *apply_out.lock().unwrap() = Some(apply);
            }),
        ));
        let scanned_link = through_link.clone();
        tokio::task::spawn_blocking(move || {
            crate::mcp::tools::record_sync_preview_in_test(
                &crate::mcp::tools::preview_local_key_in_test(&scanned_link),
                &scanned_link,
                "/",
                &replacement,
            )
        })
        .await
        .unwrap()
        .expect("the replacement preview publishes");
        let apply = apply_slot.lock().unwrap().take().expect("the apply ran");
        let (refused, refused_error) = apply.await.unwrap();
        assert!(refused_error, "{refused}");
        assert!(
            refused.to_string().contains("opening at '/dav/'")
                && refused.to_string().contains("it opens at '/' now")
                && refused.to_string().contains("preview again"),
            "refused by the replacement's record, the other root: {refused}"
        );
        assert_eq!(
            dav_writes(),
            before,
            "nothing was synced: {:?}",
            DAV_SERVED.lock().unwrap()
        );
        assert_eq!(
            *early_slot.lock().unwrap(),
            Some(false),
            "the apply finished while the publisher held the preview map"
        );
        assert_eq!(recorded(&c_child).as_deref(), Some("/dav/"));
        CredentialStore::clear_cache();
    }

    /// Review on #1712 (comment 4900143291): the preview's identity is
    /// checked before the connection sends anything, so the crypt overlay of
    /// a refused apply never runs. The profile binds a headed AeroCrypt
    /// overlay whose public config is in the local keystore and whose marker
    /// is missing on the remote: opening it publishes the marker from the
    /// keystore. A preview as login A, then an apply after the stored
    /// credential switched to login B, is refused with no request other than
    /// a PROPFIND reaching the server: no PUT, MOVE, DELETE or MKCOL of the
    /// marker or of the sync. The credential back to A, the apply runs, and
    /// the overlay's marker publication and the sync's writes are seen.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_apply_as_another_login_is_refused_before_its_overlay_writes_a_marker() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_apply_as_another_login_is_refused_before_its_overlay_writes_a_marker",
        ) {
            return;
        }
        use base64::Engine as _;
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::set_var("HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_PASSWORD");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_SALT");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic overlay apply master").unwrap();
        CredentialStore::unlock_with_master("synthetic overlay apply master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;

        // The remote: the endpoint answers its connect probes and lists an
        // empty root, so the preview completes with nothing to delete; the
        // marker is absent (an unscripted PROPFIND answers 404).
        let mut script = DavScript::new();
        for path in ["/dav", "/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        script.insert(
            ("/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/", &[])),
        );
        let addr = serve_dav_script(script).await;
        let profile = serde_json::json!({
            "id": "srv_crypt",
            "name": "crypt",
            "protocol": "webdav",
            "host": format!("http://{addr}/dav"),
            "username": "alice-sentinel-login",
            "aeroCryptOverlay": { "enabled": true, "kind": "aerocrypt", "withHeader": true },
        });
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
            .unwrap();
        let store_credential = |key: &str, kind: &str, secret: &str| {
            crate::user_partitions::store_credential_for_user(&store, user, key, kind, secret)
                .unwrap();
        };
        store_credential("server_srv_crypt", "server", "fixture-secret");
        // A valid headed overlay in the local keystore: password, salt and
        // public config of one vault.
        let salt = crate::aerocrypt::overlay::random_salt_v3();
        let bootstrap = crate::aerocrypt::overlay::OverlayConfig::v3_bootstrap(salt);
        let master_key =
            crate::aerocrypt::overlay::derive_master_key(&bootstrap, "overlay-pass").unwrap();
        let config_json = crate::aerocrypt::overlay::init_config_v3(&salt, &master_key).unwrap();
        store_credential("aerocrypt_overlay_pw_srv_crypt", "overlay", "overlay-pass");
        store_credential(
            "aerocrypt_overlay_salt_srv_crypt",
            "overlay",
            &base64::engine::general_purpose::STANDARD.encode(salt),
        );
        store_credential(
            "aerocrypt_overlay_config_srv_crypt",
            "overlay",
            &config_json,
        );

        let local = tempfile::TempDir::new().unwrap();
        std::fs::write(local.path().join("kept.txt"), b"local").unwrap();
        let pool = std::sync::Arc::new(ConnectionPool::new(2, std::time::Duration::from_secs(60)));
        let limiter = crate::mcp::security::RateLimiter::new();
        let sync = |dry_run: bool| {
            let args = serde_json::json!({
                "server": "srv_crypt",
                "local_dir": local.path().to_string_lossy(),
                "remote_dir": "/",
                "direction": "upload",
                "delete_orphans": true,
                "dry_run": dry_run,
            });
            let (pool, limiter) = (&pool, &limiter);
            async move {
                crate::mcp::tools::execute_tool("aeroftp_sync_tree", &args, pool, limiter, None)
                    .await
            }
        };
        // The requests the server saw from `from` on, by method.
        let methods_since = |from: usize| -> Vec<String> {
            DAV_SERVED.lock().unwrap()[from..]
                .iter()
                .map(|(method, ..)| method.clone())
                .collect()
        };

        let (preview, preview_error) = sync(true).await;
        assert!(!preview_error, "{preview}");
        assert_eq!(
            preview["preview_applicable"],
            serde_json::json!(true),
            "{preview}"
        );

        // The stored credential now logs in as B on the same endpoint at the
        // same folder.
        store_credential(
            "server_srv_crypt",
            "server",
            &serde_json::json!({ "username": "bob-sentinel-login", "password": "fixture-secret" })
                .to_string(),
        );
        let from = DAV_SERVED.lock().unwrap().len();
        let (apply, apply_error) = sync(false).await;
        assert!(apply_error, "{apply}");
        assert!(
            apply.to_string().contains("another login")
                && apply.to_string().contains("preview again"),
            "{apply}"
        );
        assert!(!apply.to_string().contains("sentinel-login"), "{apply}");
        let refused = methods_since(from);
        assert!(
            refused.iter().all(|method| method == "PROPFIND"),
            "the refused apply sent a request with an effect: {refused:?}"
        );

        // Control: the credential back to A, the same apply runs: the
        // overlay is unlocked (its marker publication reaches the server)
        // and the sync writes.
        store_credential("server_srv_crypt", "server", "fixture-secret");
        let from = DAV_SERVED.lock().unwrap().len();
        let (applied, _) = sync(false).await;
        assert!(!applied.to_string().contains("preview again"), "{applied}");
        let ran = DAV_SERVED.lock().unwrap()[from..].to_vec();
        assert!(
            ran.iter().any(|(method, path, ..)| method == "PUT"
                && path.starts_with("/dav/.aerocrypt.tsv.aerotmp-")),
            "the overlay of the admitted apply published its marker: {ran:?}"
        );
        assert!(
            ran.iter()
                .any(|(method, path, ..)| method == "PUT"
                    && !path.starts_with("/dav/.aerocrypt.tsv")),
            "the admitted apply uploaded: {ran:?}"
        );
        CredentialStore::clear_cache();
    }

    /// A stored "present" stays when the server answers the probe of the real
    /// `dav` folder with a redirect to another path that answers 404 (review
    /// on #1712): that 404 is about the other path, not the folder asked
    /// for, so nothing is recorded and the connection opens the stored
    /// folder. The direct 404 that does record "absent" is
    /// `present_to_absent_reopens_account_root`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_redirected_not_found_keeps_a_stored_present() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_redirected_not_found_keeps_a_stored_present",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (307, "/moved-away".to_string()),
            );
        }
        let (_provider, settled_profile, settled, stored_field, _dir) =
            connect_jgyun_dav_profile(jgyun_dav_profile(Some("present")), script).await;
        assert!(
            DAV_SERVED
                .lock()
                .unwrap()
                .iter()
                .any(|(_, path, _, status)| path == "/moved-away" && *status == 404),
            "the redirect was followed: {:?}",
            DAV_SERVED.lock().unwrap()
        );
        assert_eq!(settled, None, "no certain answer");
        assert_eq!(stored_field.as_deref(), Some("present"));
        assert_eq!(profile_initial_path(&settled_profile), "/dav/");
    }

    /// The whole path of an answer that could not be saved (review on
    /// #1712): on a read-only store the approved call is refused and told to
    /// make the store writable; once it is, the next connect saves the
    /// answer; an approval of the profile as saved then builds at the moved
    /// folder. One vault, the real profile reads throughout.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_unsaved_answer_is_approved_once_a_later_save_succeeds() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_unsaved_answer_is_approved_once_a_later_save_succeeds",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic unsaved answer master").unwrap();
        CredentialStore::unlock_with_master("synthetic unsaved answer master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let addr = serve_dav_script(script).await;
        let mut profile = jgyun_dav_profile(None);
        profile["host"] = serde_json::json!(format!("http://{addr}/dav"));
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
            .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            user,
            "server_srv_dav",
            "server",
            "fixture-secret",
        )
        .unwrap();
        let saved = || {
            crate::user_partitions::cli_list_server_profiles_for_user(&store, user)
                .unwrap()
                .into_iter()
                .find(|p| p["id"] == "srv_dav")
                .unwrap()
        };
        let db = crate::user_partitions::cli_db_path().unwrap();
        // SQLite creates the `-shm` file with the database's permissions of
        // that moment: a write is possible again only once the database and
        // its WAL companions are all writable.
        let set_read_only = |read_only: bool| {
            let mut paths = vec![db.clone()];
            if !read_only {
                for suffix in ["-wal", "-shm"] {
                    let mut companion = db.clone().into_os_string();
                    companion.push(suffix);
                    paths.push(companion.into());
                }
            }
            for path in paths.iter().filter(|path| path.exists()) {
                let mut permissions = std::fs::metadata(path).unwrap().permissions();
                permissions.set_readonly(read_only);
                std::fs::set_permissions(path, permissions).unwrap();
            }
        };
        let approved_now = profile_identity(&saved()).unwrap();

        set_read_only(true);
        let unsaved = create_provider_from_vault(
            "srv_dav",
            Some(approved_now.as_str()),
            Some(approved_now.as_str()),
        )
        .await;
        set_read_only(false);
        let refused = unsaved
            .err()
            .expect("the moved folder refuses the approval");
        assert!(
            refused.contains("is not saved") && refused.contains("profile store writable"),
            "{refused}"
        );
        assert_eq!(saved().get(crate::jianguoyun_dav_folder::FIELD), None);

        // The store is writable again: the same approval is still refused
        // (it saw the old folder), but this time the answer is saved.
        let saving = create_provider_from_vault(
            "srv_dav",
            Some(approved_now.as_str()),
            Some(approved_now.as_str()),
        )
        .await;
        let refused = saving
            .err()
            .expect("the old approval still names the old folder");
        assert!(!refused.contains("is not saved"), "{refused}");
        assert_eq!(
            saved()[crate::jianguoyun_dav_folder::FIELD],
            serde_json::json!("present")
        );

        // An approval of the profile as saved names the moved folder.
        let approved_saved = profile_identity(&saved()).unwrap();
        assert_ne!(approved_saved, approved_now);
        let (mut provider, _name, _proto, _deadline, _profile, _user, settled, _login) =
            create_provider_from_vault(
                "srv_dav",
                Some(approved_saved.as_str()),
                Some(approved_saved.as_str()),
            )
            .await
            .expect("the approval of the saved answer builds");
        assert_eq!(settled, Some(true));
        provider.connect().await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/dav/");
        CredentialStore::clear_cache();
    }

    /// CR13 round 3, decision 3: a saved or unsaved Jianguoyun answer never
    /// moves the overlay binding of a profile. With an enabled overlay (with
    /// or without a `remoteScope`) the binding, its scope and the start
    /// folder read the same whatever `jianguoyunDavFolder` says, and the
    /// profile is not probed at all, so there is no answer whose save could
    /// fail. Without an overlay the answer does move the start folder, which
    /// is what the probe and its approval check are for.
    #[test]
    fn a_dav_answer_never_moves_the_overlay_binding_of_a_profile() {
        use crate::ai_core::credential_provider::overlay_binding;
        let with_overlay = |remote_scope: Option<&str>, field: Option<&str>| {
            let mut profile = jgyun_dav_profile(field);
            profile["aeroCryptOverlay"] = serde_json::json!({"enabled": true, "kind": "aerocrypt"});
            if let Some(scope) = remote_scope {
                profile["aeroCryptOverlay"]["remoteScope"] = serde_json::json!(scope);
            }
            profile
        };
        for remote_scope in [None, Some("/dav/vault")] {
            let reference = overlay_binding(&with_overlay(remote_scope, None));
            assert!(!reference.is_null());
            for field in [Some("present"), Some("absent"), Some("garbage")] {
                let profile = with_overlay(remote_scope, field);
                assert_eq!(
                    overlay_binding(&profile),
                    reference,
                    "{remote_scope:?} {field:?}"
                );
                assert_eq!(profile_initial_path(&profile), "/dav/", "{field:?}");
                assert!(
                    !crate::jianguoyun_dav_folder::needs_probe(&profile),
                    "a profile with an enabled overlay is never probed: {field:?}"
                );
            }
        }
        // Control: with no overlay the answer is what places the start folder
        // and the profile is probed.
        assert!(crate::jianguoyun_dav_folder::needs_probe(
            &jgyun_dav_profile(None)
        ));
        assert_eq!(
            profile_initial_path(&jgyun_dav_profile(Some("present"))),
            "/dav/"
        );
        assert_eq!(
            profile_initial_path(&jgyun_dav_profile(Some("absent"))),
            "/"
        );
    }

    /// CR13 round 3, decision 3: a certain answer whose save fails (a store
    /// that cannot be written) does not make the connection unavailable. The
    /// unapproved call builds on the settled snapshot, its binding is the one
    /// the destination digest carries, and the overlay step admits that
    /// binding against the saved profile (which holds no answer). An overlay
    /// enabled by another writer meanwhile is a binding that moved and is
    /// refused there.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_answer_that_could_not_be_saved_still_connects_on_the_same_binding() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_answer_that_could_not_be_saved_still_connects_on_the_same_binding",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic unsaved binding master").unwrap();
        CredentialStore::unlock_with_master("synthetic unsaved binding master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let addr = serve_dav_script(script).await;
        let mut profile = jgyun_dav_profile(None);
        profile["host"] = serde_json::json!(format!("http://{addr}/dav"));
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
            .unwrap();
        crate::user_partitions::store_credential_for_user(
            &store,
            user,
            "server_srv_dav",
            "server",
            "fixture-secret",
        )
        .unwrap();
        let saved = || {
            crate::user_partitions::cli_list_server_profiles_for_user(&store, user)
                .unwrap()
                .into_iter()
                .find(|p| p["id"] == "srv_dav")
                .unwrap()
        };
        let db = crate::user_partitions::cli_db_path().unwrap();
        let set_read_only = |read_only: bool| {
            let mut paths = vec![db.clone()];
            if !read_only {
                for suffix in ["-wal", "-shm"] {
                    let mut companion = db.clone().into_os_string();
                    companion.push(suffix);
                    paths.push(companion.into());
                }
            }
            for path in paths.iter().filter(|path| path.exists()) {
                let mut permissions = std::fs::metadata(path).unwrap().permissions();
                permissions.set_readonly(read_only);
                std::fs::set_permissions(path, permissions).unwrap();
            }
        };

        set_read_only(true);
        let built = create_provider_from_vault("srv_dav", None, None).await;
        set_read_only(false);
        let (_provider, _name, _proto, _deadline, settled_profile, account, settled, target) =
            built.expect("a failed save alone does not refuse the connection");
        // A certain answer, applied to the snapshot, not saved.
        assert_eq!(settled, Some(true));
        assert_eq!(
            settled_profile[crate::jianguoyun_dav_folder::FIELD],
            serde_json::json!("present")
        );
        assert_eq!(saved().get(crate::jianguoyun_dav_folder::FIELD), None);
        // The binding the digest carries is the snapshot's, and the overlay
        // step admits it against the saved profile: same binding, no secret.
        assert!(target.overlay.is_null());
        assert_eq!(
            target.overlay,
            crate::ai_core::credential_provider::overlay_binding(&settled_profile)
        );
        assert!(matches!(
            overlay_secrets_admitted("srv_dav", account, &target.overlay),
            Ok(None)
        ));
        // Control, incoherent binding: an overlay enabled since is refused
        // before any unlock.
        let mut bound = saved();
        bound["aeroCryptOverlay"] = serde_json::json!({"enabled": true, "kind": "aerocrypt"});
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[bound])
            .unwrap();
        let refused = overlay_secrets_admitted("srv_dav", account, &target.overlay)
            .err()
            .expect("an overlay added since the admission is refused");
        assert!(
            refused.contains("changed while the connection was made"),
            "{refused}"
        );
        CredentialStore::clear_cache();
    }

    /// The scripted server answers its script to a PROPFIND only: the same
    /// path and Depth under another method is refused, so a probe or a
    /// listing that sent another method would fail the tests built on it.
    #[tokio::test]
    async fn the_scripted_dav_server_answers_propfind_only() {
        let mut script = DavScript::new();
        script.insert(
            ("/dav".to_string(), "0".to_string()),
            (207, dav_collection_doc("/dav")),
        );
        let addr = serve_dav_script(script).await;
        let client = reqwest::Client::new();
        let send = |method: &str| {
            client
                .request(
                    reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
                    format!("http://{addr}/dav"),
                )
                .header("Depth", "0")
                .send()
        };
        assert_eq!(send("PROPFIND").await.unwrap().status().as_u16(), 207);
        for other in ["GET", "OPTIONS", "PUT"] {
            assert_eq!(send(other).await.unwrap().status().as_u16(), 405, "{other}");
        }
    }

    /// F2/T1/T8 (b): no stored answer, a real `dav` collection: the answer
    /// becomes "present", is stored, and the provider opens `/dav/` exactly
    /// as a reconnect does, so `list("/")` sees the `dav` folder's children.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn unknown_to_present_opens_dav_root() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::unknown_to_present_opens_dav_root",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        script.insert(
            ("/dav/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/dav/", &[("inside.txt", false)])),
        );
        let (mut provider, settled_profile, settled, stored_field, _dir) =
            connect_jgyun_dav_profile(jgyun_dav_profile(None), script).await;
        assert_eq!(settled, Some(true));
        assert_eq!(
            settled_profile[crate::jianguoyun_dav_folder::FIELD],
            serde_json::json!("present")
        );
        assert_eq!(stored_field.as_deref(), Some("present"));
        provider.connect().await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/dav/");
        let entries = provider.list("/").await.unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["inside.txt"], "{names:?}");
    }

    /// A call approved while the profile opened at the account root (no
    /// answer yet) is refused when the probe finds a real `dav` folder and
    /// moves the start folder to `/dav/`: no provider is built for the
    /// approved folder's write to land in another one. The answer is
    /// recorded, so the next approval names `/dav/` (review on #1712).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_dav_answer_that_moves_the_approved_start_folder_refuses_the_call() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_dav_answer_that_moves_the_approved_start_folder_refuses_the_call",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut present = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            present.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let (result, stored_field, _dir) =
            connect_jgyun_dav_profile_approved(jgyun_dav_profile(None), present, true).await;
        let refused = result.err().expect("the moved start folder must refuse");
        assert!(
            refused.contains("changed after the call was approved"),
            "{refused}"
        );
        assert_eq!(stored_field.as_deref(), Some("present"));
    }

    /// The control of the refusal above: an answer that keeps the approved
    /// start folder (no `dav` folder, the account root) builds the provider.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_dav_answer_that_keeps_the_approved_start_folder_builds() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_dav_answer_that_keeps_the_approved_start_folder_builds",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut absent = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            absent.insert((path.to_string(), "0".to_string()), (404, String::new()));
        }
        let (result, stored_field, _dir) =
            connect_jgyun_dav_profile_approved(jgyun_dav_profile(None), absent, true).await;
        let (_provider, _name, _proto, _deadline, _profile, _user, settled, _login) =
            result.expect("an answer that keeps the approved folder builds");
        assert_eq!(settled, Some(false));
        assert_eq!(stored_field.as_deref(), Some("absent"));
    }

    /// The saved profile is edited to another server while the probe runs: the
    /// factory reads it again after the probe and refuses to hand over a
    /// provider for the server the profile no longer names (review on #1712).
    /// The unchanged-target controls are the builds above.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_profile_edited_during_the_probe_refuses_the_handoff() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_profile_edited_during_the_probe_refuses_the_handoff",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let (result, _stored, _dir) = connect_jgyun_dav_case(
            jgyun_dav_profile(None),
            script,
            DavCase {
                later_reads: Some(|profile| {
                    let mut edited = profile.clone();
                    edited["host"] = serde_json::json!("https://other.example.test/dav");
                    vec![edited]
                }),
                ..DavCase::default()
            },
        )
        .await;
        let refused = result.err().expect("an edited target must refuse");
        assert!(refused.contains("changed while connecting"), "{refused}");
    }

    /// [`a_profile_edited_during_the_probe_refuses_the_handoff`] for a profile
    /// removed while the probe runs.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_profile_removed_during_the_probe_refuses_the_handoff() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_profile_removed_during_the_probe_refuses_the_handoff",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let (result, _stored, _dir) = connect_jgyun_dav_case(
            jgyun_dav_profile(None),
            script,
            DavCase {
                later_reads: Some(|_| Vec::new()),
                ..DavCase::default()
            },
        )
        .await;
        let refused = result.err().expect("a removed profile must refuse");
        assert!(refused.contains("changed while connecting"), "{refused}");
    }

    /// The read again happens whatever the probe answered: a probe with no
    /// answer (the server fails the `stat`) records nothing, and an edit
    /// meanwhile still refuses the handoff.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_profile_edited_during_an_unanswered_probe_refuses_the_handoff() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_profile_edited_during_an_unanswered_probe_refuses_the_handoff",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert((path.to_string(), "0".to_string()), (500, String::new()));
        }
        let (result, stored, _dir) = connect_jgyun_dav_case(
            jgyun_dav_profile(None),
            script,
            DavCase {
                later_reads: Some(|profile| {
                    let mut edited = profile.clone();
                    edited["username"] = serde_json::json!("someone-else@b.c");
                    vec![edited]
                }),
                ..DavCase::default()
            },
        )
        .await;
        assert_eq!(stored, None, "an unanswered probe records nothing");
        let refused = result.err().expect("an edited target must refuse");
        assert!(refused.contains("changed while connecting"), "{refused}");
    }

    /// Another connection saves `present` (with a higher generation) while
    /// this call's probe is uncertain: the settled clone is reconciled with
    /// the fresh saved answer before the approval check, so an approval for
    /// the account root `/` is refused and no provider is built (review on
    /// #1712, comment 4893376609).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_answer_saved_during_an_uncertain_probe_refuses_a_root_approval() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_answer_saved_during_an_uncertain_probe_refuses_a_root_approval",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert((path.to_string(), "0".to_string()), (500, String::new()));
        }
        let (result, _stored, _dir) = connect_jgyun_dav_case(
            jgyun_dav_profile(None),
            script,
            DavCase {
                approved: true,
                later_reads: Some(|profile| {
                    let mut saved = profile.clone();
                    saved[crate::jianguoyun_dav_folder::FIELD] = serde_json::json!("present");
                    saved[crate::jianguoyun_dav_folder::GENERATION] = serde_json::json!(1);
                    vec![saved]
                }),
                ..DavCase::default()
            },
        )
        .await;
        let refused = result
            .err()
            .expect("a root approval must be refused once a newer present answer is saved");
        assert!(
            refused.contains("changed after the call was approved"),
            "{refused}"
        );
    }

    /// The record wait expires while another writer holds the profile list,
    /// and the reread then finds a newer saved `present` answer: the factory
    /// adopts `/dav/` and refuses the approval for `/`, but the decision it
    /// used is the saved winner, so the refusal does not carry the unsaved
    /// "make the store writable" diagnostic (review on #1712, comment
    /// 4899225723). `a_moved_start_folder_that_could_not_be_saved_says_so` is
    /// the control: with no saved winner, the diagnostic stays.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_timed_out_write_whose_reread_finds_a_saved_winner_reports_no_unsaved_diagnostic() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_timed_out_write_whose_reread_finds_a_saved_winner_reports_no_unsaved_diagnostic",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let (result, _stored, _dir) = connect_jgyun_dav_case(
            jgyun_dav_profile(None),
            script,
            DavCase {
                approved: true,
                expire_record_wait: true,
                later_reads: Some(|profile| {
                    let mut saved = profile.clone();
                    saved[crate::jianguoyun_dav_folder::FIELD] = serde_json::json!("present");
                    saved[crate::jianguoyun_dav_folder::GENERATION] = serde_json::json!(1);
                    vec![saved]
                }),
                ..DavCase::default()
            },
        )
        .await;
        let refused = result
            .err()
            .expect("the reread's saved answer moves the folder and refuses the approval");
        assert!(
            refused.contains("changed after the call was approved"),
            "{refused}"
        );
        assert!(
            !refused.contains("is not saved") && !refused.contains("profile store writable"),
            "the refusal decision is the saved winner, not the unsaved write: {refused}"
        );
    }

    /// Control for `an_answer_saved_during_an_uncertain_probe_refuses_a_root_approval`:
    /// with no newer saved answer, an uncertain probe keeps the old clone and
    /// the root approval builds at `/`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_uncertain_probe_with_no_newer_answer_keeps_the_root_approval() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_uncertain_probe_with_no_newer_answer_keeps_the_root_approval",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert((path.to_string(), "0".to_string()), (500, String::new()));
        }
        let (result, stored, _dir) = connect_jgyun_dav_case(
            jgyun_dav_profile(None),
            script,
            DavCase {
                approved: true,
                ..DavCase::default()
            },
        )
        .await;
        assert_eq!(stored, None, "an uncertain probe records nothing");
        let (_provider, _name, _proto, _deadline, settled_profile, _user, settled, _login) =
            result.expect("the root approval builds when no newer answer exists");
        assert_eq!(settled, None);
        assert_eq!(profile_initial_path(&settled_profile), "/");
    }

    /// An answer that moves the approved start folder but cannot be saved (the
    /// profile store is read-only) refuses the call and says that the answer
    /// is not saved, so a new approval would see the old folder again: the
    /// store must be writable first (review on #1712). The next test is the
    /// approval once it is saved.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_moved_start_folder_that_could_not_be_saved_says_so() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_moved_start_folder_that_could_not_be_saved_says_so",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let (result, stored, _dir) = connect_jgyun_dav_case(
            jgyun_dav_profile(None),
            script,
            DavCase {
                approved: true,
                read_only_store: true,
                ..DavCase::default()
            },
        )
        .await;
        assert_eq!(stored, None, "the read-only store kept no answer");
        let refused = result.err().expect("the moved start folder must refuse");
        assert!(
            refused.contains("changed after the call was approved")
                && refused.contains("is not saved")
                && refused.contains("profile store writable"),
            "{refused}"
        );
    }

    /// Once the answer is saved, an approval taken against the saved profile
    /// names the folder the probe chose and the call builds there.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_approval_of_the_saved_answer_builds_at_the_moved_folder() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_approval_of_the_saved_answer_builds_at_the_moved_folder",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        script.insert(
            ("/dav/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/dav/", &[("inside.txt", false)])),
        );
        let (result, stored, _dir) =
            connect_jgyun_dav_profile_approved(jgyun_dav_profile(Some("present")), script, true)
                .await;
        let (mut provider, _name, _proto, _deadline, _profile, _user, settled, _login) =
            result.expect("an approval of the saved answer builds");
        assert_eq!(settled, Some(true));
        assert_eq!(stored.as_deref(), Some("present"));
        provider.connect().await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/dav/");
    }

    /// Another writer holds the profile list when the probe's certain answer is
    /// to be recorded: a tool timeout that fires while that write waits ends
    /// the call at once (the write waits on its own thread), never after the
    /// lock wait, and no provider is handed over (review on #1712).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_tool_timeout_ends_the_call_while_the_answer_waits_for_the_lock() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_tool_timeout_ends_the_call_while_the_answer_waits_for_the_lock",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let (result, _stored, _dir) = connect_jgyun_dav_case(
            jgyun_dav_profile(None),
            script,
            DavCase {
                timeout_at_the_lock: true,
                ..DavCase::default()
            },
        )
        .await;
        assert_eq!(result.err().as_deref(), Some(TOOL_TIMED_OUT));
    }

    /// T9: the active account switches after the GUI command's gate read
    /// (under the first account) and before the probe. The factory alone
    /// captures one account: the provider is built from that account's
    /// profile and credentials, and the answer lands in that account's
    /// profile; the first account's profile with the same id is left as it
    /// was. The GUI command passes the account it captured, so its probe
    /// stays on the first account.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_switch_after_the_gate_probes_and_records_under_one_account() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_switch_after_the_gate_probes_and_records_under_one_account",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav switch master").unwrap();
        CredentialStore::unlock_with_master("synthetic dav switch master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let first = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let second = crate::user_partitions::cli_create_user(&store, "Second", None, None, None)
            .unwrap()
            .id;

        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let addr = serve_dav_script(script).await;
        // The same profile id in both accounts, told apart by user name.
        let profile_for = |username: &str| {
            let mut profile = jgyun_dav_profile(None);
            profile["host"] = serde_json::json!(format!("http://{addr}/dav"));
            profile["username"] = serde_json::json!(username);
            profile
        };
        for (user, username) in [(first, "first@b.c"), (second, "second@b.c")] {
            crate::user_partitions::cli_replace_server_profiles_for_user(
                &store,
                user,
                &[profile_for(username)],
            )
            .unwrap();
            crate::user_partitions::store_credential_for_user(
                &store,
                user,
                "server_srv_dav",
                "server",
                "fixture-secret",
            )
            .unwrap();
        }

        // The gate the GUI command runs first, under the first account.
        crate::user_partitions::cli_set_active_user(&store, first).unwrap();
        let gate = crate::user_partitions::cli_list_server_profiles_for_user(&store, first)
            .unwrap()
            .into_iter()
            .find(|p| p["id"] == "srv_dav")
            .unwrap();
        assert!(crate::jianguoyun_dav_folder::needs_probe(&gate));
        // The switch lands between the gate and the factory.
        crate::user_partitions::cli_set_active_user(&store, second).unwrap();
        let (_provider, _name, _proto, _deadline, settled_profile, user, settled, _login) =
            create_provider_from_vault("srv_dav", None, None)
                .await
                .unwrap();

        assert_eq!(user, Some(second), "the factory captures one account");
        assert_eq!(settled, Some(true));
        assert_eq!(settled_profile["username"], "second@b.c");
        let field = |user| {
            crate::user_partitions::cli_list_server_profiles_for_user(&store, user)
                .unwrap()
                .into_iter()
                .find(|p| p["id"] == "srv_dav")
                .unwrap()
                .get(crate::jianguoyun_dav_folder::FIELD)
                .cloned()
        };
        assert_eq!(field(second), Some(serde_json::json!("present")));
        assert_eq!(field(first), None, "the gate's account is not written");

        // The GUI command captures the first account before its gate read:
        // with the second still active, its probe reads the first account's
        // profile and records there (review on #1712).
        let registry = crate::provider_commands::ConnectionCancelRegistry::default();
        let endpoint = crate::user_partitions::SettleEndpoint {
            anonymous: false,
            host: Some(format!("http://{addr}/dav")),
            port: Some(443),
            scheme: None,
            username: Some("first@b.c".to_string()),
        };
        let answer = crate::user_partitions::settle_saved_under(
            &store,
            Some(first),
            "srv_dav".to_string(),
            endpoint,
            &registry,
            None,
        )
        .await
        .unwrap();
        assert_eq!(answer, Some(true), "the first account's profile was probed");
        assert_eq!(field(first), Some(serde_json::json!("present")));
        CredentialStore::clear_cache();
    }

    /// A profile whose stored credential names another user (a JSON
    /// credential from `--credential-json` or an imported backup) is not
    /// probed on any path: neither the MCP pool, which logs in as the
    /// credential's user, nor the GUI command, whose real connection logs in
    /// as the profile's user, asks about the `dav` folder or stores an answer
    /// on the profile (review on #1712).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_credential_for_another_user_records_no_dav_answer() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_credential_for_another_user_records_no_dav_answer",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic dav credential user master").unwrap();
        CredentialStore::unlock_with_master("synthetic dav credential user master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;

        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert(
                (path.to_string(), "0".to_string()),
                (207, dav_collection_doc(path)),
            );
        }
        let addr = serve_dav_script(script).await;
        let mut profile = jgyun_dav_profile(None);
        profile["host"] = serde_json::json!(format!("http://{addr}/dav"));
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, &[profile])
            .unwrap();
        let store_credential = |credential: &str| {
            crate::user_partitions::store_credential_for_user(
                &store,
                user,
                "server_srv_dav",
                "server",
                credential,
            )
            .unwrap();
        };
        let field = || {
            crate::user_partitions::cli_list_server_profiles_for_user(&store, user)
                .unwrap()
                .into_iter()
                .find(|p| p["id"] == "srv_dav")
                .unwrap()
                .get(crate::jianguoyun_dav_folder::FIELD)
                .cloned()
        };
        let probed = || {
            DAV_SERVED
                .lock()
                .unwrap()
                .iter()
                .any(|(_, path, ..)| path.starts_with("/dav/dav"))
        };
        store_credential(r#"{"username":"other@b.c","password":"pw"}"#);

        let (_provider, _name, _proto, _deadline, settled_profile, _user, settled, _login) =
            create_provider_from_vault("srv_dav", None, None)
                .await
                .unwrap();
        assert_eq!(settled, None);
        assert_eq!(profile_initial_path(&settled_profile), "/");
        let registry = crate::provider_commands::ConnectionCancelRegistry::default();
        let endpoint = || crate::user_partitions::SettleEndpoint {
            anonymous: false,
            host: Some(format!("http://{addr}/dav")),
            port: Some(443),
            scheme: None,
            username: Some("a@b.c".to_string()),
        };
        let answer = crate::user_partitions::settle_saved_under(
            &store,
            Some(user),
            "srv_dav".to_string(),
            endpoint(),
            &registry,
            None,
        )
        .await
        .unwrap();
        assert_eq!(answer, None);
        assert!(!probed(), "{:?}", DAV_SERVED.lock().unwrap());
        assert_eq!(field(), None);

        // Control: a credential for the profile's own user is probed and the
        // answer stored.
        store_credential(r#"{"username":"a@b.c","password":"pw"}"#);
        let answer = crate::user_partitions::settle_saved_under(
            &store,
            Some(user),
            "srv_dav".to_string(),
            endpoint(),
            &registry,
            None,
        )
        .await
        .unwrap();
        assert_eq!(answer, Some(true));
        assert!(probed());
        assert_eq!(field(), Some(serde_json::json!("present")));
        // A later login as B must also ignore A's already saved answer.
        store_credential(r#"{"username":"other@b.c","password":"pw"}"#);
        let (_, _, _, _, other, _, _, _login) = create_provider_from_vault("srv_dav", None, None)
            .await
            .unwrap();
        assert_eq!(profile_initial_path(&other), "/");
        let answer = crate::user_partitions::settle_saved_under(
            &store,
            Some(user),
            "srv_dav".to_string(),
            endpoint(),
            &registry,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            answer,
            Some(false),
            "the GUI must not reuse A's stored present"
        );
        assert_eq!(field(), Some(serde_json::json!("present")));
        CredentialStore::clear_cache();
    }

    /// The overlay step of a pool connect reads the binding and secrets of
    /// the account the connection was built under, whichever account is
    /// active: built under the first account (no binding), with the second
    /// (whose same-id profile is crypt-bound) active by then, or switched
    /// there and back, it reads the first account's answer, never the
    /// second's (review on #1712). A connection that began with no account
    /// is refused once one exists.
    #[test]
    fn the_overlay_step_reads_the_account_the_connection_was_built_under() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::the_overlay_step_reads_the_account_the_connection_was_built_under",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic overlay switch master").unwrap();
        CredentialStore::unlock_with_master("synthetic overlay switch master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let first = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let second = crate::user_partitions::cli_create_user(&store, "Second", None, None, None)
            .unwrap()
            .id;
        let plain = serde_json::json!({"id": "srv", "name": "srv", "protocol": "webdav",
            "host": "https://a.example/dav", "username": "a"});
        let mut bound = plain.clone();
        bound["aeroCryptOverlay"] = serde_json::json!({"enabled": true, "kind": "aerocrypt"});
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, first, &[plain])
            .unwrap();
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, second, &[bound])
            .unwrap();

        // Second active: the first account's (unbound) profile is read.
        crate::user_partitions::cli_set_active_user(&store, second).unwrap();
        assert!(matches!(
            overlay_secrets_under("srv", Some(first)),
            Ok(None)
        ));
        // The second account's own read sees its binding (no password
        // stored for it, so the bound overlay fails closed): the read
        // really follows the account it is given.
        let Err(bound_read) = overlay_secrets_under("srv", Some(second)) else {
            panic!("the second account's binding must be read");
        };
        assert!(bound_read.contains("no stored password"), "{bound_read}");
        // Switched back to the first: the same answer.
        crate::user_partitions::cli_set_active_user(&store, first).unwrap();
        assert!(matches!(
            overlay_secrets_under("srv", Some(first)),
            Ok(None)
        ));
        // No account at the capture, one now: refused.
        assert_eq!(
            overlay_secrets_under("srv", None).err().as_deref(),
            Some(crate::user_partitions::ACCOUNT_CHANGED)
        );
        CredentialStore::clear_cache();
    }

    /// An account that activates between the overlay list check and the
    /// password read stops the connection with ACCOUNT_CHANGED: the
    /// password read must not read as "no password" and fall through to a
    /// keyfile-only attempt with the legacy scope's digest (review on
    /// #1712, comment 4893376525). The keyfile is a FIFO: the resolving
    /// thread blocks opening it after the list check, and a writer thread
    /// activates the account while it is blocked there, before any bytes
    /// arrive.
    #[cfg(unix)]
    #[test]
    fn an_account_change_between_the_list_and_the_password_read_stops_a_keyfile_only_overlay() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::an_account_change_between_the_list_and_the_password_read_stops_a_keyfile_only_overlay",
        ) {
            return;
        }
        use std::io::Write;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_PASSWORD");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_KEYFILE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_SALT");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic overlay race master").unwrap();
        CredentialStore::unlock_with_master("synthetic overlay race master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let first = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        // The connection captured no account (legacy): clear the active row.
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute("DELETE FROM global_state WHERE key = 'active_user_id'", [])
                .unwrap();
        }
        assert!(
            crate::user_partitions::cli_get_active_user(&store)
                .unwrap()
                .is_none(),
            "the legacy capture must start with no active account"
        );
        let fifo = dir.path().join("overlay.keyfile");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: a NUL-terminated path that lives for the call.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let bound = serde_json::json!({"id": "srv_fifo", "name": "srv_fifo",
            "protocol": "webdav", "host": "https://a.example/dav", "username": "a",
            "aeroCryptOverlay": {"enabled": true, "kind": "aerocrypt"}});
        store
            .store(
                "config_server_profiles",
                &serde_json::to_string(&vec![bound]).unwrap(),
            )
            .unwrap();
        store
            .store(
                "aerocrypt_overlay_keyfile_path_srv_fifo",
                fifo.to_str().unwrap(),
            )
            .unwrap();
        // No overlay password is stored or in the environment: without the
        // account-change stop this resolves as a keyfile-only overlay.
        let writer_fifo = fifo.clone();
        let writer = std::thread::spawn(move || {
            // A nonblocking write open succeeds only once the resolving
            // thread is blocked reading the FIFO (after its list check);
            // before that it fails with ENXIO and we retry.
            let mut file = loop {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&writer_fifo)
                {
                    Ok(file) => break file,
                    Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) => panic!("open FIFO for writing: {error}"),
                }
            };
            // The account activates while the reader is blocked in the
            // keyfile read, i.e. after the list check, before the password
            // read. The active row is written directly: this thread cannot
            // hold the session test lock (the resolving thread holds it),
            // and only the row matters to the legacy read that follows.
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO global_state(key, value, updated_at) \
                 VALUES('active_user_id', ?1, 1)",
                rusqlite::params![first.to_string()],
            )
            .unwrap();
            drop(conn);
            file.write_all(b"synthetic keyfile bytes").unwrap();
        });
        let result = overlay_secrets_under("srv_fifo", None);
        writer.join().unwrap();
        let error = result
            .err()
            .expect("an account change before the password read must stop the overlay");
        assert!(
            error.starts_with(crate::user_partitions::ACCOUNT_CHANGED),
            "expected ACCOUNT_CHANGED, got: {error}"
        );
        CredentialStore::clear_cache();
    }

    /// The keyfile digest of a legacy (`None`) scope is refused with
    /// ACCOUNT_CHANGED once an account is active, so a digest resolved from
    /// the shared vault cannot be used after the account changed; with no
    /// active account the same scope resolves the digest (review on #1712,
    /// comment 4893376525).
    #[test]
    fn the_keyfile_digest_refuses_a_legacy_scope_once_an_account_is_active() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::the_keyfile_digest_refuses_a_legacy_scope_once_an_account_is_active",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_KEYFILE");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic keyfile digest master").unwrap();
        CredentialStore::unlock_with_master("synthetic keyfile digest master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let keyfile = dir.path().join("owner.keyfile");
        let contents = crate::aerocrypt::generate_keyfile_v1();
        std::fs::write(&keyfile, &contents).unwrap();
        store
            .store(
                "aerocrypt_overlay_keyfile_path_srv_digest",
                keyfile.to_str().unwrap(),
            )
            .unwrap();
        // An account is active (the migrated fixture account): a legacy
        // scope must not hand out the shared vault's digest.
        let refused = crate::crypt_overlay_provider::resolve_profile_keyfile_digest_for(
            &store,
            None,
            "srv_digest",
        )
        .unwrap_err();
        assert!(
            refused.starts_with(crate::user_partitions::ACCOUNT_CHANGED),
            "expected ACCOUNT_CHANGED, got: {refused}"
        );
        // Control: with no active account the legacy scope resolves it.
        {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute("DELETE FROM global_state WHERE key = 'active_user_id'", [])
                .unwrap();
        }
        assert_eq!(
            crate::crypt_overlay_provider::resolve_profile_keyfile_digest_for(
                &store,
                None,
                "srv_digest",
            )
            .unwrap(),
            Some(crate::aerocrypt::keyfile_digest_from_file(contents.as_bytes()).unwrap())
        );
        CredentialStore::clear_cache();
    }

    /// Control for the account-change tests above: with no account change,
    /// a keyfile-only AeroCrypt overlay (no stored password, a resolved
    /// keyfile digest) still resolves with an empty password.
    #[test]
    fn a_keyfile_only_overlay_still_resolves_without_an_account_change() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_keyfile_only_overlay_still_resolves_without_an_account_change",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_PASSWORD");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_KEYFILE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_SALT");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic keyfile only master").unwrap();
        CredentialStore::unlock_with_master("synthetic keyfile only master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let first = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let keyfile = dir.path().join("owner.keyfile");
        let contents = crate::aerocrypt::generate_keyfile_v1();
        std::fs::write(&keyfile, &contents).unwrap();
        let bound = serde_json::json!({"id": "srv_keyfile", "name": "srv_keyfile",
            "protocol": "webdav", "host": "https://a.example/dav", "username": "a",
            "aeroCryptOverlay": {"enabled": true, "kind": "aerocrypt"}});
        crate::user_partitions::cli_replace_server_profiles_for_user(&store, first, &[bound])
            .unwrap();
        crate::user_partitions::store_credential_for_user_typed_dual(
            &store,
            first,
            "aerocrypt_overlay_keyfile_path_srv_keyfile",
            "crypt",
            keyfile.to_str().unwrap(),
        )
        .unwrap();
        let secrets = overlay_secrets_under("srv_keyfile", Some(first))
            .unwrap()
            .expect("a keyfile-only overlay resolves");
        assert_eq!(secrets.1, "", "a keyfile-only vault unlocks with \"\"");
        assert_eq!(
            secrets.3,
            Some(crate::aerocrypt::keyfile_digest_from_file(contents.as_bytes()).unwrap())
        );
        CredentialStore::clear_cache();
    }

    /// F2 (c): a stored "present" the probe cannot confirm (the server
    /// answers 500) keeps its answer and its root: nothing is written, the
    /// current rule decides, and the provider still opens `/dav/`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn present_stays_on_probe_error() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::present_stays_on_probe_error",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            script.insert((path.to_string(), "0".to_string()), (500, String::new()));
        }
        script.insert(
            ("/dav/dav/".to_string(), "1".to_string()),
            (207, dav_listing_doc("/dav/dav/", &[("inside.txt", false)])),
        );
        let (mut provider, settled_profile, settled, stored_field, _dir) =
            connect_jgyun_dav_profile(jgyun_dav_profile(Some("present")), script).await;
        assert_eq!(settled, None);
        assert_eq!(
            settled_profile[crate::jianguoyun_dav_folder::FIELD],
            serde_json::json!("present")
        );
        assert_eq!(stored_field.as_deref(), Some("present"));
        provider.connect().await.unwrap();
        assert_eq!(provider.pwd().await.unwrap(), "/dav/");
        let entries = provider.list("/").await.unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["inside.txt"], "{names:?}");
    }

    thread_local! {
        static AFTER_LEGACY_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
        static AFTER_LEGACY_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// The barrier between the legacy list read of a legacy overlay read
    /// and the account check repeated after it.
    pub(super) fn after_the_legacy_list_read() {
        if let Some(hook) = AFTER_LEGACY_READ.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
    }

    /// The barrier between the no-account check of a legacy overlay read
    /// and its profile list read (`resolve_overlay_secrets_in`).
    pub(super) fn after_the_legacy_account_check() {
        if let Some(hook) = AFTER_LEGACY_CHECK.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
    }

    /// Review on #1712 (I4356): a connection that began with no account
    /// reads its overlay from the legacy list, never from an account
    /// activated between its no-account check and the list read. The
    /// legacy profile is crypt-bound and the account's same-id profile is
    /// not: read from the account, the overlay step would answer "no
    /// overlay" and the pool would hand out the raw provider. Reversed, the
    /// unbound legacy profile still refuses once an account is active.
    #[test]
    fn a_legacy_overlay_read_never_follows_an_account_activated_meanwhile() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_legacy_overlay_read_never_follows_an_account_activated_meanwhile",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let dir = tempfile::TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", dir.path());
        std::env::remove_var("AEROFTP_USER_PASSPHRASE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_PASSWORD");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_KEYFILE");
        std::env::remove_var("AEROFTP_CRYPT_OVERLAY_SALT");
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic legacy overlay master").unwrap();
        CredentialStore::unlock_with_master("synthetic legacy overlay master", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let account = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let plain = serde_json::json!({"id": "srv", "name": "srv", "protocol": "webdav",
            "host": "https://a.example/dav", "username": "a"});
        let mut bound = plain.clone();
        bound["aeroCryptOverlay"] = serde_json::json!({"enabled": true, "kind": "aerocrypt"});
        let deactivate = || {
            let conn = crate::user_partitions::open_or_init_cli().unwrap();
            conn.execute("DELETE FROM global_state WHERE key = 'active_user_id'", [])
                .unwrap();
        };
        let activate_on_the_barrier = move || {
            AFTER_LEGACY_CHECK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let conn = crate::user_partitions::open_or_init_cli().unwrap();
                    conn.execute(
                        "INSERT OR REPLACE INTO global_state(key, value, updated_at) \
                         VALUES('active_user_id', ?1, 1)",
                        rusqlite::params![account.to_string()],
                    )
                    .unwrap();
                }));
            });
        };
        for (legacy, in_account) in [(&bound, &plain), (&plain, &bound)] {
            crate::user_partitions::cli_replace_server_profiles_for_user(
                &store,
                account,
                std::slice::from_ref(in_account),
            )
            .unwrap();
            store
                .store(
                    "config_server_profiles",
                    &serde_json::to_string(&vec![legacy.clone()]).unwrap(),
                )
                .unwrap();
            // Control: no activation, the legacy list answers.
            deactivate();
            let control = overlay_secrets_under("srv", None);
            if legacy == &bound {
                let error = control.err().expect("the legacy binding is read");
                assert!(error.contains("no stored password"), "{error}");
            } else {
                assert!(matches!(control, Ok(None)));
            }
            // The account activates between the check and the list read.
            deactivate();
            activate_on_the_barrier();
            let refused = overlay_secrets_under("srv", None);
            assert_eq!(
                refused.err().as_deref(),
                Some(crate::user_partitions::ACCOUNT_CHANGED),
                "legacy bound: {}",
                legacy == &bound
            );
            // The account is active only while the list is read: the check
            // after the read sees no account, so the answer is the one of
            // the list read, which must be the legacy one.
            deactivate();
            activate_on_the_barrier();
            AFTER_LEGACY_READ.with(|hook| *hook.borrow_mut() = Some(Box::new(deactivate)));
            let answered = overlay_secrets_under("srv", None);
            if legacy == &bound {
                let error = answered.err().expect("the legacy binding is read");
                assert!(error.contains("no stored password"), "{error}");
            } else {
                assert!(matches!(answered, Ok(None)), "{:?}", answered.err());
            }
        }
        CredentialStore::clear_cache();
    }

    /// A connect of a profile saved with the certificate check off, whose
    /// probe answers `status` for `/dav`; with `turned_on`, the profile read
    /// again after the probe has the check on.
    async fn connect_with_the_certificate_check(
        status: u16,
        turned_on: bool,
    ) -> Result<(), String> {
        let mut relaxed = jgyun_dav_profile(None);
        relaxed["options"] = serde_json::json!({ "verifyCert": false });
        let mut script = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            let body = if status == 207 {
                dav_collection_doc(path)
            } else {
                String::new()
            };
            script.insert((path.to_string(), "0".to_string()), (status, body));
        }
        let later_reads: Option<fn(&serde_json::Value) -> Vec<serde_json::Value>> = if turned_on {
            Some(|profile| {
                let mut checked = profile.clone();
                checked["options"] = serde_json::json!({ "verifyCert": true });
                vec![checked]
            })
        } else {
            None
        };
        let (result, _stored, _dir) = connect_jgyun_dav_case(
            relaxed,
            script,
            DavCase {
                later_reads,
                ..DavCase::default()
            },
        )
        .await;
        result.map(|_| ())
    }

    /// Review on #1712 (I4359): the factory builds the provider from the
    /// profile it read before the probe, so a profile whose connection
    /// settings changed during the probe (the certificate check turned on)
    /// refuses the handoff, here after a certain answer.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_certificate_check_turned_on_during_a_certain_probe_refuses_the_handoff() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_certificate_check_turned_on_during_a_certain_probe_refuses_the_handoff",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let refused = connect_with_the_certificate_check(207, true)
            .await
            .unwrap_err();
        assert!(refused.contains("changed while connecting"), "{refused}");
    }

    /// [`a_certificate_check_turned_on_during_a_certain_probe_refuses_the_handoff`]
    /// after a probe with no answer.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_certificate_check_turned_on_during_an_unanswered_probe_refuses_the_handoff() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::a_certificate_check_turned_on_during_an_unanswered_probe_refuses_the_handoff",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let refused = connect_with_the_certificate_check(500, true)
            .await
            .unwrap_err();
        assert!(refused.contains("changed while connecting"), "{refused}");
    }

    /// Control: the same settings read again build the provider.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn unchanged_certificate_settings_build_after_the_probe() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::unchanged_certificate_settings_build_after_the_probe",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        connect_with_the_certificate_check(207, false)
            .await
            .unwrap();
    }

    /// Review on #1712 (I4361): this call's probe records `absent`, and a
    /// second connection records `present` (a later generation) before
    /// this call reads the profile again. The folder follows the winning
    /// answer, and so does the answer handed back, which the GUI gives
    /// precedence over the saved field: never `Some(false)` with `/dav/`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_answer_handed_back_follows_the_reconciled_folder() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::pool::tests::the_answer_handed_back_follows_the_reconciled_folder",
        ) {
            return;
        }
        let _env = crate::test_env::lock();
        let _partition = crate::user_partitions::test_lock();
        let mut absent = dav_connect_answers();
        for path in ["/dav/dav", "/dav/dav/"] {
            absent.insert((path.to_string(), "0".to_string()), (404, String::new()));
        }
        let (result, stored, _dir) = connect_jgyun_dav_case(
            jgyun_dav_profile(None),
            absent,
            DavCase {
                later_reads: Some(|profile| {
                    let mut saved = profile.clone();
                    saved[crate::jianguoyun_dav_folder::FIELD] = serde_json::json!("present");
                    saved[crate::jianguoyun_dav_folder::GENERATION] = serde_json::json!(2);
                    vec![saved]
                }),
                ..DavCase::default()
            },
        )
        .await;
        assert_eq!(stored.as_deref(), Some("absent"), "this call's own record");
        let (_provider, _name, _proto, _deadline, settled_profile, _user, settled, _login) =
            result.expect("the reconciled folder builds");
        assert_eq!(profile_initial_path(&settled_profile), "/dav/");
        assert_eq!(settled, Some(true));
        // What the GUI command returns for the endpoint it connects.
        let endpoint: crate::user_partitions::SettleEndpoint =
            serde_json::from_value(serde_json::json!({
                "host": settled_profile["host"],
                "port": settled_profile["port"],
                "username": settled_profile["username"],
            }))
            .unwrap();
        assert_eq!(endpoint.answer(&settled_profile, settled), Some(true));
        // Control (`a_dav_answer_that_keeps_the_approved_start_folder_builds`):
        // with no newer answer saved, this call's `Some(false)` stands.
    }
}
