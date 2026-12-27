//! Tauri implementations of AI Core traits
//!
//! Wraps existing AppHandle, ProviderState, AppState for backward compatibility.
//! The GUI continues to work exactly as before via these wrappers.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use async_trait::async_trait;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};

use super::credential_provider::{
    CredentialProvider, ProviderExtraOptions, ServerCredentials, ServerProfile,
};
use super::event_sink::{EventSink, ToolProgress};
use super::remote_backend::{RemoteBackend, StorageQuota};
use crate::ai_stream::StreamChunk;
use crate::providers::{AbandonedUpload, ProviderType, RemoteEntry, StorageProvider};
use crate::AppState;

// ─── TauriEventSink ────────────────────────────────────────────────────

/// PERF-01: coalesce text deltas into larger chunks before crossing the webview
/// IPC bridge. Without this every provider token produced one `app.emit`
/// (JSON-serialize + IPC round-trip), which in turn drove a full message-list
/// re-render and a smooth scroll per token on the frontend.
const COALESCE_FLUSH_BYTES: usize = 256;
const COALESCE_FLUSH_MILLIS: u128 = 40;

struct CoalesceState {
    buf: String,
    last_flush: std::time::Instant,
}

/// Wraps Tauri AppHandle to emit events to the frontend.
pub struct TauriEventSink {
    pub(crate) app: AppHandle,
    coalesce: std::sync::Mutex<CoalesceState>,
}

/// Build a content-only `StreamChunk` (no thinking/tool/usage/done flags), used
/// to emit a coalesced batch of text deltas.
fn content_only_chunk(content: String) -> StreamChunk {
    StreamChunk {
        native_turn: None,
        content,
        done: false,
        tool_calls: None,
        input_tokens: None,
        output_tokens: None,
        thinking: None,
        thinking_done: None,
        cache_creation_input_tokens: None,
        cache_read_input_tokens: None,
    }
}

impl TauriEventSink {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            coalesce: std::sync::Mutex::new(CoalesceState {
                buf: String::new(),
                last_flush: std::time::Instant::now(),
            }),
        }
    }
}

impl EventSink for TauriEventSink {
    fn emit_stream_chunk(&self, stream_id: &str, chunk: &StreamChunk) {
        let event_name = format!("ai-stream-{}", stream_id);

        // A "pure content" chunk carries only text. Thinking, tool calls, usage
        // and the terminal `done` chunk are emitted unbuffered so semantics and
        // ordering are unchanged; buffered text is flushed before each of them.
        let is_pure_content = !chunk.content.is_empty()
            && !chunk.done
            && chunk.tool_calls.is_none()
            && chunk.input_tokens.is_none()
            && chunk.output_tokens.is_none()
            && chunk.thinking.is_none()
            && chunk.thinking_done.is_none()
            && chunk.cache_creation_input_tokens.is_none()
            && chunk.cache_read_input_tokens.is_none();

        if is_pure_content {
            let to_emit = {
                let mut state = match self.coalesce.lock() {
                    Ok(s) => s,
                    Err(p) => p.into_inner(),
                };
                state.buf.push_str(&chunk.content);
                if state.buf.len() >= COALESCE_FLUSH_BYTES
                    || state.last_flush.elapsed().as_millis() >= COALESCE_FLUSH_MILLIS
                {
                    state.last_flush = std::time::Instant::now();
                    Some(std::mem::take(&mut state.buf))
                } else {
                    None
                }
            };
            if let Some(content) = to_emit {
                let _ = self.app.emit(&event_name, &content_only_chunk(content));
            }
            return;
        }

        // Non-content chunk: flush any pending text first to preserve order.
        let pending = {
            let mut state = match self.coalesce.lock() {
                Ok(s) => s,
                Err(p) => p.into_inner(),
            };
            state.last_flush = std::time::Instant::now();
            if state.buf.is_empty() {
                None
            } else {
                Some(std::mem::take(&mut state.buf))
            }
        };
        if let Some(content) = pending {
            let _ = self.app.emit(&event_name, &content_only_chunk(content));
        }
        let _ = self.app.emit(&event_name, chunk);
    }

    fn emit_tool_progress(&self, progress: &ToolProgress) {
        let _ = self.app.emit(
            "ai-tool-progress",
            json!({
                "tool": progress.tool,
                "current": progress.current,
                "total": progress.total,
                "item": progress.item,
            }),
        );
    }

    fn emit_app_control(&self, event_name: &str, payload: &Value) {
        const ALLOWED_EVENTS: &[&str] = &["ai-set-theme", "ai-sync-control", "ai-tool-progress"];
        if ALLOWED_EVENTS.contains(&event_name) {
            let _ = self.app.emit(event_name, payload.clone());
        }
    }
}

// ─── VaultCredentialProvider ───────────────────────────────────────────

/// Reads credentials from the encrypted vault.db via CredentialStore.
pub struct VaultCredentialProvider;

impl CredentialProvider for VaultCredentialProvider {
    fn list_servers(&self) -> Result<Vec<ServerProfile>, String> {
        let store = crate::credential_store::CredentialStore::from_cache()
            .ok_or_else(|| "Credential vault not open. Unlock the vault first.".to_string())?;
        // The active user's servers, the list `find_server_by_name_or_id`
        // resolves a name against: the legacy blob alone missed every
        // partitioned profile of a multi-user install.
        crate::ai_core::cli_impl::active_server_profiles(&store)
    }

    fn get_credentials(&self, server_id: &str) -> Result<ServerCredentials, String> {
        let store = crate::credential_store::CredentialStore::from_cache()
            .ok_or_else(|| "Credential vault not open".to_string())?;
        // MUV-3: per-user store (active user) with fallback to the legacy vault.
        let json_str = crate::user_partitions::resolve_active_credential(
            &store,
            &format!("server_{}", server_id),
        )
        .map_err(|e| format!("No credentials stored for server '{}': {}", server_id, e))?
        .ok_or_else(|| format!("No credentials stored for server '{}'", server_id))?
        .to_string();

        #[derive(serde::Deserialize)]
        struct Creds {
            #[serde(default)]
            server: String,
            #[serde(default)]
            username: String,
            #[serde(default)]
            password: String,
        }
        let c: Creds = serde_json::from_str(&json_str).map_err(|e| e.to_string())?;
        Ok(ServerCredentials {
            server: c.server,
            username: c.username,
            password: c.password,
        })
    }

    fn get_extra_options(&self, server_id: &str) -> Result<ProviderExtraOptions, String> {
        const SENSITIVE_KEYS: &[&str] = &[
            "password",
            "access_token",
            "refresh_token",
            "api_key",
            "secret",
            "token",
            "oauth_token",
            "oauth_token_secret",
            "server",
            "username",
        ];

        let store = crate::credential_store::CredentialStore::from_cache()
            .ok_or_else(|| "Credential vault not open".to_string())?;
        // MUV-3: per-user store (active user) with fallback to the legacy vault.
        let json_str = crate::user_partitions::resolve_active_credential(
            &store,
            &format!("server_{}", server_id),
        )
        .ok()
        .flatten()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "{}".to_string());
        let val: Value = serde_json::from_str(&json_str).unwrap_or(json!({}));
        let mut opts = ProviderExtraOptions::new();
        if let Some(obj) = val.as_object() {
            for (k, v) in obj {
                let lower = k.to_lowercase();
                if SENSITIVE_KEYS.iter().any(|s| lower == *s) {
                    continue;
                }
                if let Some(s) = v.as_str() {
                    opts.insert(k.clone(), s.to_string());
                }
            }
        }
        Ok(opts)
    }
}

// ─── TauriRemoteBackend ──────────────────────────────────────────────

type ActiveProviderArc = Arc<tokio::sync::Mutex<Option<Box<dyn StorageProvider>>>>;

/// Remote backend for GUI tool calls (TOOLS-01).
///
/// Previously this struct borrowed `&'a ProviderState` / `&'a AppState`, which
/// could never satisfy the `'static` bound of `Arc<dyn RemoteBackend>`; that is
/// exactly why `TauriToolCtx::remote_backend` was a permanent error stub and
/// every GUI remote tool failed at runtime. It now owns `'static` handles, so it
/// can be wrapped in an `Arc` and returned:
///
/// * `Active` resolves the live `ProviderState`/`AppState` managed state per
///   call (the GUI's "operate on the active connection" contract).
/// * `Temp` holds a vault-resolved provider for a named server, mirroring the
///   CLI/MCP named-server path.
pub enum TauriRemoteBackend {
    Active {
        app: AppHandle,
    },
    Temp {
        provider: tokio::sync::Mutex<Box<dyn StorageProvider>>,
    },
}

const MAX_AI_DOWNLOAD_SIZE: u64 = 50 * 1024 * 1024;

impl TauriRemoteBackend {
    /// Clone the active provider `Arc` out of managed state so we never hold the
    /// Tauri `State` guard across an `.await`.
    fn active_provider(app: &AppHandle) -> ActiveProviderArc {
        app.state::<crate::provider_commands::ProviderState>()
            .provider
            .clone()
    }

    /// While the overlay of the live connection is closed, a tool changes
    /// nothing in its folder: it neither writes there past the encryption nor
    /// deletes what is stored encrypted. Asked under the provider lock, which
    /// closing the overlay holds.
    fn guard_raw_write(app: &AppHandle, op: &str, paths: &[&str]) -> Result<(), String> {
        app.state::<crate::provider_commands::ProviderState>()
            .guard_no_raw_crypt_write_outside(op, paths)
    }
}

/// The path of a version as the raw-write guard reads it. A version of an S3
/// object is named by its key, which counts from the root of the bucket with or
/// without the leading slash; elsewhere the path stays as it is.
pub(crate) fn version_path(provider: ProviderType, path: &str) -> String {
    match provider {
        ProviderType::S3 => format!("/{}", path.trim_start_matches('/')),
        _ => path.to_string(),
    }
}

/// The folder that holds everything a purge of `prefix` can reach. The server
/// compares keys by their first characters, so `Va` reaches `Vault/` too: only
/// what comes before the last slash is a folder.
pub(crate) fn purged_folder(prefix: &str) -> String {
    let key = prefix.trim_start_matches('/');
    format!("/{}", key.rfind('/').map_or("", |end| &key[..end]))
}

async fn legacy_ftp_list_for_display(
    manager: &mut crate::ftp::FtpManager,
    path: &str,
) -> Result<Vec<RemoteEntry>, crate::providers::ProviderError> {
    let mut lease = super::ftp_manager_provider::FtpManagerProvider::borrow(manager);
    lease.provider.list_for_display(path).await
}

async fn legacy_ftp_list(
    manager: &mut crate::ftp::FtpManager,
    path: &str,
) -> Result<Vec<RemoteEntry>, String> {
    let mut lease = super::ftp_manager_provider::FtpManagerProvider::borrow(manager);
    lease.provider.list(path).await.map_err(|e| e.to_string())
}

async fn legacy_ftp_search(
    manager: &mut crate::ftp::FtpManager,
    path: &str,
    pattern: &str,
) -> Result<Vec<RemoteEntry>, String> {
    let mut lease = super::ftp_manager_provider::FtpManagerProvider::borrow(manager);
    crate::providers::find_or_walk(&mut lease.provider, path, pattern)
        .await
        .map_err(|e| e.to_string())
}

async fn legacy_ftp_stat(
    manager: &mut crate::ftp::FtpManager,
    path: &str,
) -> Result<RemoteEntry, String> {
    let mut lease = super::ftp_manager_provider::FtpManagerProvider::borrow(manager);
    lease.provider.stat(path).await.map_err(|e| e.to_string())
}

#[async_trait]
impl RemoteBackend for TauriRemoteBackend {
    async fn supports_upload_if_absent(&self) -> bool {
        match self {
            Self::Active { app } => Self::active_provider(app)
                .lock()
                .await
                .as_ref()
                .is_some_and(|p| p.supports_upload_if_absent()),
            Self::Temp { provider } => provider.lock().await.supports_upload_if_absent(),
        }
    }
    async fn upload_if_absent(&self, local: &str, remote: &str) -> Result<bool, String> {
        match self {
            Self::Active { app } => {
                let state = Self::active_provider(app);
                let mut guard = state.lock().await;
                let provider = guard
                    .as_mut()
                    .ok_or("No active provider supports conditional upload")?;
                Self::guard_raw_write(app, "Upload", &[remote])?;
                crate::providers::create_only_upload(provider.as_mut(), local, remote)
                    .await
                    .map_err(|e| e.to_string())
            }
            Self::Temp { provider } => {
                crate::providers::create_only_upload(provider.lock().await.as_mut(), local, remote)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }
    async fn list_abandoned_uploads(
        &self,
        path: &str,
    ) -> Result<Option<Vec<AbandonedUpload>>, String> {
        match self {
            Self::Active { app } => {
                let state = Self::active_provider(app);
                let mut guard = state.lock().await;
                match guard.as_mut() {
                    Some(p) => p
                        .list_abandoned_uploads(path)
                        .await
                        .map_err(|e| e.to_string()),
                    // The legacy ftp_manager path has no such concept.
                    None => Ok(None),
                }
            }
            Self::Temp { provider } => provider
                .lock()
                .await
                .list_abandoned_uploads(path)
                .await
                .map_err(|e| e.to_string()),
        }
    }
    async fn cancel_abandoned_upload(&self, id: &str) -> Result<(), String> {
        match self {
            Self::Active { app } => {
                let state = Self::active_provider(app);
                let mut guard = state.lock().await;
                let provider = guard
                    .as_mut()
                    .ok_or("No active provider supports abandoned upload cancel")?;
                provider
                    .cancel_abandoned_upload(id)
                    .await
                    .map_err(|e| e.to_string())
            }
            Self::Temp { provider } => provider
                .lock()
                .await
                .cancel_abandoned_upload(id)
                .await
                .map_err(|e| e.to_string()),
        }
    }
    async fn listing_is_authoritative(&self) -> bool {
        match self {
            Self::Active { app } => {
                if let Some(provider) = Self::active_provider(app).lock().await.as_ref() {
                    return provider.listing_is_authoritative();
                }
                // The legacy path below uses strict FtpManagerProvider probes.
                app.state::<AppState>()
                    .ftp_manager
                    .lock()
                    .await
                    .is_connected()
            }
            Self::Temp { provider } => provider.lock().await.listing_is_authoritative(),
        }
    }
    async fn is_connected(&self) -> bool {
        match self {
            TauriRemoteBackend::Active { app } => {
                if Self::active_provider(app).lock().await.is_some() {
                    return true;
                }
                app.state::<AppState>()
                    .ftp_manager
                    .lock()
                    .await
                    .is_connected()
            }
            TauriRemoteBackend::Temp { .. } => true,
        }
    }

    async fn provider_type(&self) -> Option<ProviderType> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref p) = *Self::active_provider(app).lock().await {
                    return Some(p.provider_type());
                }
                // The legacy `ftp_manager` fallback has no provider_type() of
                // its own and is FTP by construction, so name it here as a
                // deliberate line, not as a default.
                Some(ProviderType::Ftp)
            }
            TauriRemoteBackend::Temp { provider } => Some(provider.lock().await.provider_type()),
        }
    }

    async fn list(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return p.list(path).await.map_err(|e| e.to_string());
                }
                let app_state = app.state::<AppState>();
                let mut manager = app_state.ftp_manager.lock().await;
                legacy_ftp_list(&mut manager, path).await
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .list(path)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn list_for_display(&self, path: &str) -> Result<Vec<RemoteEntry>, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return p.list_for_display(path).await.map_err(|e| e.to_string());
                }
                let app_state = app.state::<AppState>();
                let mut manager = app_state.ftp_manager.lock().await;
                legacy_ftp_list_for_display(&mut manager, path)
                    .await
                    .map_err(|e| e.to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .list_for_display(path)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn list_with_gaps(&self, path: &str) -> Result<(Vec<RemoteEntry>, bool), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return p.list_with_gaps(path).await.map_err(|e| e.to_string());
                }
                // The legacy session refuses a listing with gaps.
                let app_state = app.state::<AppState>();
                let mut manager = app_state.ftp_manager.lock().await;
                Ok((legacy_ftp_list(&mut manager, path).await?, false))
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .list_with_gaps(path)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn stat(&self, path: &str) -> Result<RemoteEntry, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return p.stat(path).await.map_err(|e| e.to_string());
                }
                let app_state = app.state::<AppState>();
                let mut manager = app_state.ftp_manager.lock().await;
                legacy_ftp_stat(&mut manager, path).await
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .stat(path)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn download_to_bytes(&self, path: &str) -> Result<Vec<u8>, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return download_provider_bytes(p, path).await;
                }
                let app_state = app.state::<AppState>();
                let mut mgr = app_state.ftp_manager.lock().await;
                mgr.download_to_bytes(path).await.map_err(|e| e.to_string())
            }
            TauriRemoteBackend::Temp { provider } => {
                let mut guard = provider.lock().await;
                download_provider_bytes(&mut guard, path).await
            }
        }
    }

    async fn download_to_bytes_capped(
        &self,
        path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return p
                        .download_to_bytes_capped(path, max_bytes)
                        .await
                        .map_err(|e| e.to_string());
                }
                // Legacy FTP-manager fallback has no streaming-capped read;
                // enforce the cap after the read so the limit is still honest.
                let app_state = app.state::<AppState>();
                let mut mgr = app_state.ftp_manager.lock().await;
                let data = mgr
                    .download_to_bytes(path)
                    .await
                    .map_err(|e| e.to_string())?;
                if data.len() as u64 > max_bytes {
                    return Err(format!(
                        "Download exceeded the {:.0} MB cap.",
                        max_bytes as f64 / 1_048_576.0,
                    ));
                }
                Ok(data)
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .download_to_bytes_capped(path, max_bytes)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn upload_from_bytes(&self, data: &[u8], path: &str) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    Self::guard_raw_write(app, "Upload", &[path])?;
                    return upload_provider_bytes(p, data, path).await;
                }
                let app_state = app.state::<AppState>();
                let mut mgr = app_state.ftp_manager.lock().await;
                let staged =
                    crate::ai_core::gui_tools::stage_private_temp("aeroftp_upload_", data)?;
                mgr.upload_file(crate::ai_core::gui_tools::staged_path(&staged)?, path)
                    .await
                    .map_err(|e| e.to_string())
            }
            TauriRemoteBackend::Temp { provider } => {
                let mut guard = provider.lock().await;
                upload_provider_bytes(&mut guard, data, path).await
            }
        }
    }

    async fn download(&self, remote: &str, local: &str) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return p
                        .download_checked(remote, local, None, None)
                        .await
                        .map_err(|e| e.to_string());
                }
                let app_state = app.state::<AppState>();
                let mut mgr = app_state.ftp_manager.lock().await;
                mgr.download_file(remote, local)
                    .await
                    .map_err(|e| e.to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .download_checked(remote, local, None, None)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn upload(&self, local: &str, remote: &str) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    Self::guard_raw_write(app, "Upload", &[remote])?;
                    return p
                        .upload(local, remote, None)
                        .await
                        .map_err(|e| e.to_string());
                }
                let app_state = app.state::<AppState>();
                let mut mgr = app_state.ftp_manager.lock().await;
                mgr.upload_file(local, remote)
                    .await
                    .map_err(|e| e.to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .upload(local, remote, None)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn upload_bulk(
        &self,
        items: &[crate::providers::bulk::BulkTransferItem],
    ) -> Option<Result<Vec<crate::providers::bulk::BulkTransferOutcome>, String>> {
        let result = match self {
            TauriRemoteBackend::Active { app } => {
                // The legacy `ftp_manager` fallback has no native bulk.
                let provider = Self::active_provider(app);
                let mut guard = provider.lock().await;
                let p = guard.as_mut()?;
                let targets: Vec<&str> = items.iter().map(|i| i.remote_path.as_str()).collect();
                // No items is the question whether there is a native bulk.
                if !targets.is_empty() {
                    if let Err(refused) = Self::guard_raw_write(app, "Upload", &targets) {
                        return Some(Err(refused));
                    }
                }
                super::remote_backend::provider_upload_bulk(p.as_mut(), items).await
            }
            TauriRemoteBackend::Temp { provider } => {
                let mut guard = provider.lock().await;
                super::remote_backend::provider_upload_bulk(guard.as_mut(), items).await
            }
        };
        result.map_err(|e| e.to_string()).transpose()
    }

    async fn delete(&self, path: &str) -> Result<(), String> {
        // Without `recursive` a directory goes only when it is empty: a
        // provider's `delete` or `rmdir` of a folder takes its content along
        // on several backends (see `providers::remove_empty_directory`).
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    Self::guard_raw_write(app, "Delete", &[path])?;
                    return crate::providers::delete_non_recursive(p.as_mut(), path)
                        .await
                        .map_err(|e| e.to_string());
                }
                let app_state = app.state::<AppState>();
                let mut mgr = app_state.ftp_manager.lock().await;
                mgr.remove(path).await.map_err(|e| e.to_string())
            }
            TauriRemoteBackend::Temp { provider } => {
                let mut guard = provider.lock().await;
                crate::providers::delete_non_recursive(guard.as_mut(), path)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    async fn delete_recursive(&self, path: &str) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    Self::guard_raw_write(app, "Delete", &[path])?;
                    return crate::providers::delete_recursive(p.as_mut(), path)
                        .await
                        .map_err(|e| e.to_string());
                }
                // The legacy FtpManager path exposes no recursive remove, and
                // faking it with a per-entry walk here would hide the failure.
                Err("recursive delete requires an active provider connection".to_string())
            }
            TauriRemoteBackend::Temp { provider } => {
                let mut guard = provider.lock().await;
                crate::providers::delete_recursive(guard.as_mut(), path)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    async fn mkdir(&self, path: &str) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    Self::guard_raw_write(app, "Create directory", &[path])?;
                    return p.mkdir(path).await.map_err(|e| e.to_string());
                }
                let app_state = app.state::<AppState>();
                let mut mgr = app_state.ftp_manager.lock().await;
                mgr.mkdir(path).await.map_err(|e| e.to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .mkdir(path)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    Self::guard_raw_write(app, "Rename", &[from, to])?;
                    return p.rename(from, to).await.map_err(|e| e.to_string());
                }
                let app_state = app.state::<AppState>();
                let mut mgr = app_state.ftp_manager.lock().await;
                mgr.rename(from, to).await.map_err(|e| e.to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .rename(from, to)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn replace(&self, from: &str, to: &str) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    Self::guard_raw_write(app, "Replace", &[from, to])?;
                    return p.replace(from, to).await.map_err(|e| e.to_string());
                }
                // No StorageProvider active: this branch is a plain FTP
                // session, and `FtpManager::replace` is `RNFR`/`RNTO`, which
                // carries none of the SFTP prohibition that G119 is about.
                let app_state = app.state::<AppState>();
                let mut mgr = app_state.ftp_manager.lock().await;
                mgr.replace(from, to).await.map_err(|e| e.to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .replace(from, to)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn supports_atomic_replace(&self) -> Result<bool, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return p.supports_atomic_replace().await.map_err(|e| e.to_string());
                }
                // Plain FTP, as in `replace` above. `true` here carries the
                // meaning the trait gives it, "no known obstacle" and not
                // "verified": `RNFR`/`RNTO` is not forbidden from replacing
                // the way SFTP protocol 3 is. Whether a given server actually
                // replaces is ITS business and is not measured here, and
                // `FtpManager::replace` names the known exception, IIS FTP,
                // which refuses with 550. On such a server this answer is
                // optimistic and the failure arrives at publication instead
                // of at the preflight.
                //
                // It is nonetheless the answer this path already gave before
                // the question had a name, so nothing on it gets worse; what
                // would be wrong is answering for a provider nobody asked,
                // which is why the branch above asks it.
                Ok(true)
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .supports_atomic_replace()
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn replace_sets_aside(&self) -> Result<bool, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref p) = *Self::active_provider(app).lock().await {
                    return Ok(p.replace_sets_aside());
                }
                // Plain FTP: `RNFR`/`RNTO` replaces in one step where the
                // server allows it (see `supports_atomic_replace` above) and
                // sets nothing aside.
                Ok(false)
            }
            TauriRemoteBackend::Temp { provider } => Ok(provider.lock().await.replace_sets_aside()),
        }
    }

    async fn supports_chmod(&self) -> Result<bool, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref p) = *Self::active_provider(app).lock().await {
                    return Ok(p.supports_chmod());
                }
                // Plain FTP: `stat` is not available on this fallback, so no
                // mode is ever read here to be set again.
                Ok(false)
            }
            TauriRemoteBackend::Temp { provider } => Ok(provider.lock().await.supports_chmod()),
        }
    }

    async fn chmod(&self, path: &str, mode: u32) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    Self::guard_raw_write(app, "Set permissions", &[path])?;
                    return p.chmod(path, mode).await.map_err(|e| e.to_string());
                }
                Err("chmod is not supported on the FTP fallback".to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .chmod(path, mode)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn search(&self, path: &str, pattern: &str) -> Result<Vec<RemoteEntry>, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return crate::providers::find_or_walk(p.as_mut(), path, pattern)
                        .await
                        .map_err(|e| e.to_string());
                }
                let app_state = app.state::<AppState>();
                let mut manager = app_state.ftp_manager.lock().await;
                legacy_ftp_search(&mut manager, path, pattern).await
            }
            TauriRemoteBackend::Temp { provider } => {
                let mut provider = provider.lock().await;
                crate::providers::find_or_walk(provider.as_mut(), path, pattern)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    async fn storage_info(&self) -> Result<StorageQuota, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return provider_storage_quota(p).await;
                }
                Err("storage quota not supported on FTP fallback".to_string())
            }
            TauriRemoteBackend::Temp { provider } => {
                let mut guard = provider.lock().await;
                provider_storage_quota(&mut guard).await
            }
        }
    }

    async fn transfer_capabilities(
        &self,
    ) -> Result<Option<crate::transfer_dag::TransferCapabilities>, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref p) = *Self::active_provider(app).lock().await {
                    return Ok(Some(p.transfer_capabilities()));
                }
                Ok(None)
            }
            TauriRemoteBackend::Temp { provider } => {
                Ok(Some(provider.lock().await.transfer_capabilities()))
            }
        }
    }

    async fn list_versions(
        &self,
        path: &str,
    ) -> Result<Vec<crate::providers::FileVersion>, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return p.list_versions(path).await.map_err(|e| e.to_string());
                }
                Err("versions require an active provider connection".to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .list_versions(path)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn restore_version(&self, path: &str, version_id: &str) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    let named = version_path(p.provider_type(), path);
                    Self::guard_raw_write(app, "Restore version", &[&named])?;
                    return p
                        .restore_version(path, version_id)
                        .await
                        .map_err(|e| e.to_string());
                }
                Err("versions require an active provider connection".to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .restore_version(path, version_id)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn delete_version(&self, path: &str, version_id: &str) -> Result<(), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    let named = version_path(p.provider_type(), path);
                    Self::guard_raw_write(app, "Delete version", &[&named])?;
                    return crate::providers::purge_version_guarded(p.as_mut(), path, version_id)
                        .await
                        .map_err(|e| e.to_string());
                }
                Err("versions require an active provider connection".to_string())
            }
            TauriRemoteBackend::Temp { provider } => {
                let mut guard = provider.lock().await;
                crate::providers::purge_version_guarded(guard.as_mut(), path, version_id)
                    .await
                    .map_err(|e| e.to_string())
            }
        }
    }

    async fn list_object_versions(
        &self,
        prefix: &str,
        include_noncurrent: bool,
    ) -> Result<Vec<crate::providers::TrashEntry>, String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    return p
                        .list_object_versions(prefix, include_noncurrent)
                        .await
                        .map_err(|e| e.to_string());
                }
                Err("trash browse requires an active provider connection".to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .list_object_versions(prefix, include_noncurrent)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    async fn empty_object_versions(
        &self,
        prefix: &str,
        include_noncurrent: bool,
        dry_run: bool,
    ) -> Result<(u64, u64), String> {
        match self {
            TauriRemoteBackend::Active { app } => {
                if let Some(ref mut p) = *Self::active_provider(app).lock().await {
                    if !dry_run {
                        Self::guard_raw_write(app, "Empty trash", &[&purged_folder(prefix)])?;
                    }
                    return p
                        .empty_object_versions(prefix, include_noncurrent, dry_run)
                        .await
                        .map_err(|e| e.to_string());
                }
                Err("trash empty requires an active provider connection".to_string())
            }
            TauriRemoteBackend::Temp { provider } => provider
                .lock()
                .await
                .empty_object_versions(prefix, include_noncurrent, dry_run)
                .await
                .map_err(|e| e.to_string()),
        }
    }
}

async fn download_provider_bytes(
    p: &mut Box<dyn StorageProvider>,
    path: &str,
) -> Result<Vec<u8>, String> {
    if let Ok(entry) = p.stat(path).await {
        if entry.size > MAX_AI_DOWNLOAD_SIZE {
            return Err(format!(
                "File too large ({:.1} MB). Limit is {} MB.",
                entry.size as f64 / 1_048_576.0,
                MAX_AI_DOWNLOAD_SIZE / 1_048_576
            ));
        }
    }
    p.download_to_bytes(path).await.map_err(|e| e.to_string())
}

async fn upload_provider_bytes(
    p: &mut Box<dyn StorageProvider>,
    data: &[u8],
    path: &str,
) -> Result<(), String> {
    // Write data to a private temp file (0600, created new: the name was
    // predictable and the mode the default before, deep-scan 96), upload,
    // and let the handle remove it.
    let staged = crate::ai_core::gui_tools::stage_private_temp("aeroftp_upload_", data)?;
    p.upload(crate::ai_core::gui_tools::staged_path(&staged)?, path, None)
        .await
        .map_err(|e| e.to_string())
}

async fn provider_storage_quota(p: &mut Box<dyn StorageProvider>) -> Result<StorageQuota, String> {
    let info = p.storage_info().await.map_err(|e| e.to_string())?;
    Ok(StorageQuota {
        used: info.used,
        total: info.total,
        available: info.free,
    })
}

// ─── TauriToolCtx ─────────────────────────────────────────────────────

use crate::ai_core::tools::{Surfaces, ToolCtx};
use std::sync::Arc;

pub struct TauriToolCtx {
    pub app: AppHandle,
    pub sink: TauriEventSink,
    pub creds: VaultCredentialProvider,
    pub context_local_path: Option<String>,
    pub approval_grant_id: Option<String>,
    pub session_id: Option<String>,
    /// The token of the chat turn this call belongs to, flipped by
    /// `ai_cancel_tool_turn` when the user presses Stop (M9).
    pub cancel: Option<tokio_util::sync::CancellationToken>,
    /// The connection identity each approved profile id had when the call
    /// was approved: a named server is then reached by that id only, and
    /// only while it still connects there.
    pub approved_identities: std::collections::HashMap<String, String>,
    /// The open connection the chat turn of this call started on.
    pub gui_target: Option<u64>,
}

impl TauriToolCtx {
    /// The context of a call approved for `targets`: each profile it names is
    /// reached by its id, and only while it still connects where it did at
    /// the approval.
    pub fn approved_for(mut self, targets: &[crate::ai_core::tools::ApprovedTarget]) -> Self {
        self.approved_identities = targets
            .iter()
            .filter_map(|target| target.profile.clone())
            .collect();
        self
    }
}

#[async_trait]
impl ToolCtx for TauriToolCtx {
    fn cancel_token(&self) -> Option<&tokio_util::sync::CancellationToken> {
        self.cancel.as_ref()
    }
    fn event_sink(&self) -> &dyn EventSink {
        &self.sink
    }
    fn credentials(&self) -> &dyn CredentialProvider {
        &self.creds
    }
    async fn remote_backend(&self, server_id: &str) -> Result<Arc<dyn RemoteBackend>, String> {
        // TOOLS-01 / W1-2: an empty server selects the live active connection
        // (the GUI's default contract); a named server resolves a vault profile
        // and builds a temp provider, mirroring the CLI/MCP named-server path.
        if server_id.trim().is_empty() {
            return Ok(Arc::new(TauriRemoteBackend::Active {
                app: self.app.clone(),
            }));
        }
        // An approved change names its profile by id (`args_pinned_to`): it
        // is reached by that id only, never by a part of a name, and only
        // while it connects where it did at the approval. A read keeps the
        // name lookup.
        let expected = self.approved_identity(server_id);
        let servers = crate::ai_tools::load_saved_servers()?;
        let server = crate::ai_tools::resolve_approved_server(&servers, server_id, expected)?;
        let provider = crate::ai_tools::create_temp_provider_expecting(&server, expected).await?;
        Ok(Arc::new(TauriRemoteBackend::Temp {
            provider: tokio::sync::Mutex::new(provider),
        }))
    }
    fn context_local_path(&self) -> Option<&str> {
        self.context_local_path.as_deref()
    }
    fn approval_grant_id(&self) -> Option<&str> {
        self.approval_grant_id.as_deref()
    }
    fn approved_identity(&self, profile_id: &str) -> Option<&str> {
        self.approved_identities.get(profile_id).map(String::as_str)
    }
    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }
    fn gui_target(&self) -> Option<u64> {
        self.gui_target
    }
    fn tauri_app_handle(&self) -> Option<tauri::AppHandle> {
        Some(self.app.clone())
    }
    fn surface(&self) -> Surfaces {
        Surfaces::GUI
    }
}

#[cfg(test)]
mod ftp_probe_tests {
    use super::*;
    use crate::providers::ProviderError;

    #[tokio::test]
    async fn probe_contract_gui_legacy_ftp_list_preserves_a_proven_missing_directory() {
        let address = crate::ftp::exists_tests::vsftpd_like().await;
        let mut manager = crate::ftp::FtpManager::new();
        manager.connect(&address).await.unwrap();
        manager.login("u", "p").await.unwrap();
        assert!(matches!(
            legacy_ftp_list(&mut manager, "/missing").await,
            Err(ref error) if error == &ProviderError::NotFound("/missing".into()).to_string()
        ));
        assert!(matches!(
            legacy_ftp_list(&mut manager, "/denied").await,
            Err(ref error) if error.starts_with("Permission denied:")
        ));
        // The listing AeroAgent shows tells the two apart as well.
        assert!(matches!(
            legacy_ftp_list_for_display(&mut manager, "/missing").await,
            Err(ProviderError::NotFound(_))
        ));
        assert!(matches!(
            legacy_ftp_list_for_display(&mut manager, "/denied").await,
            Err(ProviderError::PermissionDenied(_))
        ));
        assert!(manager.is_connected());
        assert_eq!(manager.current_path(), "/");
    }

    #[tokio::test]
    async fn probe_contract_gui_legacy_ftp_uses_real_metadata_and_keeps_the_session() {
        let address = crate::ftp::exists_tests::vsftpd_like().await;
        let mut manager = crate::ftp::FtpManager::new();
        manager.connect(&address).await.unwrap();
        manager.login("u", "p").await.unwrap();
        manager.change_dir("/d").await.unwrap();
        assert_eq!(manager.current_path(), "/d", "fixture must track CWD");
        let outcome = legacy_ftp_stat(&mut manager, "/.hidden").await;
        assert!(
            matches!(outcome, Ok(ref entry) if entry.name == ".hidden"),
            "{outcome:?}"
        );
        assert!(manager.is_connected());
        assert_eq!(manager.current_path(), "/d");
        let entries = legacy_ftp_list(&mut manager, "/").await.unwrap();
        assert!(entries.iter().any(|entry| entry.name == "a.txt"));
        assert!(manager.is_connected());
        assert_eq!(manager.current_path(), "/d");
    }

    #[tokio::test]
    async fn legacy_display_listing_keeps_readable_rows_and_restores_the_gui_session() {
        let (port, _) = crate::providers::ftp::walk_scope_tests::tree_server(&[
            ("/", &["shown/", "x/"]),
            ("/shown", &["keep.txt"]),
            ("/x", &["visible\r\nbroken"]),
        ])
        .await;
        let mut manager = crate::ftp::FtpManager::new();
        manager.connect(&format!("127.0.0.1:{port}")).await.unwrap();
        manager.login("u", "p").await.unwrap();
        manager.change_dir("/shown").await.unwrap();
        let displayed = crate::providers::CallWarnings::default()
            .scope(legacy_ftp_list_for_display(&mut manager, "/x"))
            .await
            .expect("the readable row is kept");
        assert_eq!(displayed.len(), 1);
        assert_eq!(displayed[0].name, "visible");
        assert!(manager.is_connected());
        assert_eq!(manager.current_path(), "/shown");
    }

    #[tokio::test]
    async fn delete_version_refuses_when_listing_is_denied_or_live_without_sending_delete() {
        use crate::providers::probe_fake::ProbeFake;
        use crate::providers::FileVersion;
        use std::sync::{Arc, Mutex};

        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut fake = ProbeFake::new();
        fake.shared_writes = Some(Arc::clone(&writes));
        fake.list_versions_error = Some(|| ProviderError::PermissionDenied("listing".into()));
        let denied_backend = TauriRemoteBackend::Temp {
            provider: tokio::sync::Mutex::new(
                Box::new(fake) as Box<dyn crate::providers::StorageProvider>
            ),
        };
        let err = denied_backend
            .delete_version("/f.bin", "v1")
            .await
            .unwrap_err();
        assert!(err.contains("cannot tell the live version"), "{err}");
        assert!(writes.lock().unwrap().is_empty(), "{:?}", writes.lock());

        let mut fake_live = ProbeFake::new();
        fake_live.shared_writes = Some(Arc::clone(&writes));
        fake_live.versions = vec![
            FileVersion {
                id: "v2".into(),
                modified: None,
                size: 10,
                modified_by: None,
                deleted: false,
            },
            FileVersion {
                id: "v1".into(),
                modified: None,
                size: 5,
                modified_by: None,
                deleted: false,
            },
        ];
        let live_backend = TauriRemoteBackend::Temp {
            provider: tokio::sync::Mutex::new(
                Box::new(fake_live) as Box<dyn crate::providers::StorageProvider>
            ),
        };
        let err = live_backend
            .delete_version("/f.bin", "v2")
            .await
            .unwrap_err();
        assert!(err.contains("current version"), "{err}");
        assert!(writes.lock().unwrap().is_empty(), "{:?}", writes.lock());

        live_backend.delete_version("/f.bin", "v1").await.unwrap();
        assert_eq!(*writes.lock().unwrap(), ["delete_version /f.bin v1"]);
    }
}
