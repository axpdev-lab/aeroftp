use crate::ai_core::local_tools::{get_str_opt, resolve_local_path, validate_path, PathPolicy};
use crate::ai_core::pinned_source::PinnedSource;
use crate::ai_core::tools::ToolError;
use crate::ai_tools::{
    download_from_provider, emit_tool_progress, has_ftp, has_provider, join_remote_path,
    load_saved_servers, open_copy_pair, path_basename, resolve_approved_server,
    validate_remote_path,
};
use serde_json::{json, Value};
use tauri::{Emitter, Manager};

fn get_str_s(args: &Value, key: &str) -> Result<String, String> {
    crate::ai_core::local_tools::get_str(args, key).map_err(|e| e.to_string())
}
fn get_str_array_s(args: &Value, key: &str) -> Result<Vec<String>, String> {
    crate::ai_core::local_tools::value_as_string_array(args, key).map_err(|e| e.to_string())
}

/// Expand a local directory for AeroAgent upload, keeping its top-level name.
/// Whether `sync_preview` can compare a remote name with the local folder:
/// one plain path component under this platform's rules, so it names an entry
/// of that folder and nothing outside it. A backslash is a separator only on
/// Windows; on Unix `report\\2026.txt` is an ordinary name.
fn preview_remote_name_comparable(name: &str) -> bool {
    let mut parts = std::path::Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(std::path::Component::Normal(_)), None)
    ) && !name.contains('/')
        && !(cfg!(windows) && name.contains('\\'))
}

/// The files directly in `local_path` that `sync_preview` compares, with
/// their sizes, and how many entries the policy left out: a protected entry
/// is neither listed nor sized.
fn list_preview_local_files(
    local_path: &str,
    policy: &PathPolicy,
) -> Result<(std::collections::HashMap<String, u64>, usize), String> {
    let mut files = std::collections::HashMap::new();
    let mut protected = 0usize;
    for entry in std::fs::read_dir(local_path)
        .map_err(|e| format!("Failed to read local directory: {}", e))?
        .filter_map(|e| e.ok())
    {
        if policy.refuses(&entry.path()) {
            protected += 1;
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                files.insert(entry.file_name().to_string_lossy().to_string(), meta.len());
            }
        }
    }
    Ok((files, protected))
}

fn expand_upload_directory(base: &std::path::Path) -> Result<Vec<(String, String)>, String> {
    let mut expanded_paths = Vec::new();
    // Walk directory recursively
    let base = base.to_path_buf();
    let mut stack = vec![base.clone()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| format!("Failed to read directory {}: {}", dir.display(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("Directory entry error: {}", e))?;
            let entry_path = entry.path();
            // Like CLI `put -r` and the sync scan, never follow symlinks.
            let file_type = entry
                .file_type()
                .map_err(|e| format!("Failed to read file type {}: {}", entry_path.display(), e))?;
            if file_type.is_dir() {
                stack.push(entry_path);
            } else if file_type.is_file() {
                let rel = entry_path
                    .strip_prefix(&base)
                    .map(|r| r.to_string_lossy().to_string())
                    .unwrap_or_else(|_| {
                        entry_path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string()
                    });
                let dir_name = base
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                let remote_rel = format!("{}/{}", dir_name, rel);
                expanded_paths.push((entry_path.to_string_lossy().to_string(), remote_rel));
            }
        }
    }
    Ok(expanded_paths)
}

/// Crypt-overlay guard for the AeroAgent `gui_tools` paths.
///
/// Delegates to the shared
/// [`ProviderState::guard_no_raw_crypt_write_outside`]: while the overlay of the
/// session is closed, a tool works outside its folder and is refused in it. The
/// read paths (`download_files`, `sync_preview`, `preview_edit`) call it too, so
/// a raw read never returns ciphertext.
fn guard_no_raw_crypt_write<P: AsRef<str>>(
    state: &tauri::State<'_, crate::provider_commands::ProviderState>,
    op: &str,
    paths: &[P],
) -> Result<(), String> {
    let paths: Vec<&str> = paths.iter().map(AsRef::as_ref).collect();
    state.guard_no_raw_crypt_write_outside(op, &paths)
}

/// Publish the edited text staged at `local_temp` over `path` on the
/// connected provider (AeroAgent `remote_edit`), the way the CLI `edit` and
/// the MCP `aeroftp_edit` do: a temporary beside the file, then `replace`.
///
/// Asked first (G119): without an atomic replace the edit is refused before
/// anything is written, unless `allow_non_atomic` is set and the backend's
/// replace sets the previous file aside. An upload over the file in place,
/// what this path did until 4.2.0, leaves a partial file when it breaks.
///
/// The replace puts a new file in the target's place, which the upload in
/// place did not: a symbolic link is refused before anything is staged,
/// and the mode of the file is set on the temporary before the replace. A
/// mode that could not be set is reported through
/// [`crate::providers::report_warning`] once the edit is done.
async fn publish_remote_edit(
    provider: &mut dyn crate::providers::StorageProvider,
    local_temp: &str,
    path: &str,
    allow_non_atomic: bool,
) -> Result<(), String> {
    let publish = crate::providers::ensure_edit_can_replace(
        provider,
        path,
        allow_non_atomic,
        "`allow_non_atomic` true",
    )
    .await
    .map_err(|e| e.to_string())?;
    let original = crate::providers::inspect_edit_target(provider, path)
        .await
        .map_err(|e| e.to_string())?;
    let remote_temp = crate::ai_core::remote_tools::edit_temp_path(path);
    if let Err(e) = provider.upload(local_temp, &remote_temp, None).await {
        let _ = provider.delete(&remote_temp).await;
        return Err(e.to_string());
    }
    let not_kept =
        crate::providers::keep_edit_original(provider, &remote_temp, path, &original).await;
    // A replace, the destination being the file just read, or a creation
    // where the preflight passed only because that file had gone since.
    if let Err(e) = publish.publish(provider, &remote_temp, path).await {
        let _ = provider.delete(&remote_temp).await;
        return Err(e.to_string());
    }
    if let Some(warning) = not_kept {
        tracing::warn!("{warning}");
        crate::providers::report_warning(warning);
    }
    Ok(())
}

/// [`publish_remote_edit`] on the legacy FTP session ([`crate::ftp::FtpManager`],
/// the GUI's `connect_ftp` with no provider active), which until 4.2.1 stored
/// the new text over the file in place. The manager is lent to a
/// [`FtpManagerProvider`](super::ftp_manager_provider::FtpManagerProvider) for
/// the publish and put back afterwards, also if the future is dropped.
async fn publish_remote_edit_on_ftp_manager(
    manager: &mut crate::ftp::FtpManager,
    local_temp: &str,
    path: &str,
    allow_non_atomic: bool,
) -> Result<(), String> {
    let mut lease = super::ftp_manager_provider::FtpManagerProvider::borrow(manager);
    publish_remote_edit(&mut lease.provider, local_temp, path, allow_non_atomic).await
}

/// One file of `upload_files`: reported as uploaded only when the upload went
/// through and its source is still the file the policy checked, else as an
/// error naming it.
pub(crate) fn record_upload_outcome(
    source: &PinnedSource,
    sent: Result<(), String>,
    name: String,
    uploaded: &mut Vec<String>,
    errors: &mut Vec<Value>,
) {
    match source.settle_upload(sent) {
        Ok(()) => uploaded.push(name),
        Err(e) => errors.push(json!({ "file": name, "error": e })),
    }
}

/// The remote side `upload_files` writes through, so the steps of one file
/// can run against a recording fake in a test.
#[async_trait::async_trait]
pub(crate) trait UploadRemote: Send {
    /// Make one remote folder; an existing one is fine, and a failure is the
    /// upload's to report.
    async fn mkdir(&mut self, path: &str);
    /// Upload one file: the outer error ends the whole call (no connection
    /// at all), the inner one is that file's.
    async fn upload(&mut self, local: &str, remote: &str) -> Result<Result<(), String>, String>;
}

/// The live connection: the provider when one is active, else the legacy
/// FTP session, looked up again for every call as before.
struct LiveUploadRemote<'a> {
    state: &'a crate::provider_commands::ProviderState,
    app_state: &'a crate::AppState,
}

#[async_trait::async_trait]
impl UploadRemote for LiveUploadRemote<'_> {
    async fn mkdir(&mut self, path: &str) {
        if has_provider(self.state).await {
            let mut provider = self.state.provider.lock().await;
            // Asked again under the lock: the overlay may have been closed since
            // the call began.
            let refused = self
                .state
                .guard_no_raw_crypt_write_outside("upload_files", &[path])
                .is_err();
            if let Some(p) = provider.as_mut().filter(|_| !refused) {
                let _ = p.mkdir(path).await;
            }
        } else if has_ftp(self.app_state).await {
            let mut manager = self.app_state.ftp_manager.lock().await;
            let _ = manager.mkdir(path).await;
        }
    }

    async fn upload(&mut self, local: &str, remote: &str) -> Result<Result<(), String>, String> {
        if has_provider(self.state).await {
            let mut provider = self.state.provider.lock().await;
            let provider = provider
                .as_mut()
                .ok_or_else(|| "No active provider connection".to_string())?;
            // As in `mkdir`.
            if let Err(refused) = self
                .state
                .guard_no_raw_crypt_write_outside("upload_files", &[remote])
            {
                return Ok(Err(refused));
            }
            Ok(provider
                .upload(local, remote, None)
                .await
                .map_err(|e| e.to_string()))
        } else if has_ftp(self.app_state).await {
            let mut manager = self.app_state.ftp_manager.lock().await;
            Ok(manager
                .upload_file(local, remote)
                .await
                .map_err(|e| e.to_string()))
        } else {
            Ok(Err("Not connected to any server".to_string()))
        }
    }
}

/// The remote path a file of `upload_files` goes to.
fn upload_target(remote_dir: &str, rel_path: &str) -> String {
    format!("{}/{}", remote_dir.trim_end_matches('/'), rel_path)
}

/// One file of `upload_files`. The file the policy approves is the file sent
/// (deep scan item 27): pinned before any remote side effect, its parent
/// folders included, and checked again after the upload. A refused source is
/// that file's error, with nothing done on the remote side for it; the others
/// still go. `progress` is told the file's name just before its upload.
pub(crate) async fn upload_one_file(
    remote: &mut dyn UploadRemote,
    local_path: &str,
    rel_path: &str,
    remote_dir: &str,
    progress: &(dyn Fn(&str) + Send + Sync),
    uploaded: &mut Vec<String>,
    errors: &mut Vec<Value>,
) -> Result<(), String> {
    let display_name = rel_path.to_string();
    let source = match PinnedSource::pin(local_path, "path", |path, label| {
        validate_path(path, label).map_err(ToolError::Denied)
    }) {
        Ok(source) => source,
        Err(e) => {
            errors.push(json!({ "file": display_name, "error": e.to_string() }));
            return Ok(());
        }
    };
    let remote_path = upload_target(remote_dir, rel_path);

    // Ensure remote parent directory exists (create each level)
    if let Some(parent) = std::path::Path::new(&remote_path).parent() {
        let parent_str = parent.to_string_lossy().to_string();
        let base = remote_dir.trim_end_matches('/');
        if parent_str != base {
            // Build list of directories to create, from shallowest to deepest
            let rel_to_base = parent_str.strip_prefix(base).unwrap_or(&parent_str);
            let parts: Vec<&str> = rel_to_base.split('/').filter(|s| !s.is_empty()).collect();
            let mut current = base.to_string();
            for part in &parts {
                current = format!("{}/{}", current, part);
                remote.mkdir(&current).await;
            }
        }
    }

    progress(&display_name);
    let result = remote.upload(source.path(), &remote_path).await?;
    record_upload_outcome(&source, result, display_name, uploaded, errors);
    Ok(())
}

async fn execute_cross_profile_entries_with(
    source_provider: &mut dyn crate::providers::StorageProvider,
    dest_provider: &mut dyn crate::providers::StorageProvider,
    entries: &[crate::cross_profile_transfer::CrossProfileTransferEntry],
    source_name: &str,
    dest_name: &str,
    skip_existing: bool,
) -> Result<Value, String> {
    use crate::cross_profile_transfer::{
        copy_one_file, copy_one_file_if_absent, skip_existing_decision, CopyFileOutcome,
        SkipExistingDecision,
    };

    let mut transferred = 0u64;
    let mut skipped = 0u64;
    let mut failed = 0u64;
    let mut errors: Vec<String> = Vec::new();

    for entry in entries {
        let mut create_only = false;
        if skip_existing {
            match skip_existing_decision(
                source_provider.mtime_precision(),
                &mut *dest_provider,
                &entry.dest_path,
                entry,
            )
            .await
            {
                Ok(SkipExistingDecision::Skip) => {
                    skipped += 1;
                    continue;
                }
                Ok(SkipExistingDecision::Copy) => {}
                Ok(SkipExistingDecision::CreateOnly) => {
                    create_only = true;
                }
                Err(e) => {
                    failed += 1;
                    if errors.len() < 5 {
                        errors.push(format!(
                            "{}: {}",
                            entry.display_name,
                            crate::cross_profile_transfer::skip_existing_probe_message(
                                &entry.dest_path,
                                &e,
                            )
                        ));
                    }
                    continue;
                }
            }
        }
        if create_only {
            match copy_one_file_if_absent(&mut *source_provider, &mut *dest_provider, entry).await {
                Ok(CopyFileOutcome::Copied) => transferred += 1,
                Ok(CopyFileOutcome::SkippedExisting) => skipped += 1,
                Err(e) => {
                    failed += 1;
                    if errors.len() < 5 {
                        errors.push(format!("{}: {}", entry.display_name, e));
                    }
                }
            }
            continue;
        }
        match copy_one_file(
            &mut *source_provider,
            &mut *dest_provider,
            &entry.source_path,
            &entry.dest_path,
            entry.modified.as_deref(),
        )
        .await
        {
            Ok(()) => transferred += 1,
            Err(e) => {
                failed += 1;
                if errors.len() < 5 {
                    errors.push(format!("{}: {}", entry.display_name, e));
                }
            }
        }
    }

    if let Err(err) = source_provider.disconnect().await {
        eprintln!(
            "ai_tools: failed to disconnect source provider after execute: {}",
            err
        );
    }
    if let Err(err) = dest_provider.disconnect().await {
        eprintln!(
            "ai_tools: failed to disconnect destination provider after execute: {}",
            err
        );
    }

    Ok(json!({
        "source": source_name,
        "destination": dest_name,
        "transferred": transferred,
        "skipped": skipped,
        "failed": failed,
        "errors": errors,
    }))
}

pub async fn dispatch_gui_tool(
    ctx: &dyn crate::ai_core::tools::ToolCtx,
    tool_name: &str,
    args: &Value,
) -> Result<Value, ToolError> {
    let app = ctx
        .tauri_app_handle()
        .ok_or_else(|| ToolError::Exec("Requires GUI".into()))?;
    let state = app.state::<crate::provider_commands::ProviderState>();
    let app_state = app.state::<crate::AppState>();
    let context_local_path = ctx.context_local_path().map(|s| s.to_string());

    let result: Result<Value, String> = async {
        match tool_name {
        "gui_state" | "gui_wait" | "gui_run" => {
            let object = args.as_object().ok_or("invalid_args")?;
            let allowed: &[&str] = match tool_name {
                "gui_state" => &[],
                "gui_wait" => &["condition", "timeout_ms"],
                _ => &["intent", "profile_id", "panel", "view", "path", "names", "mode", "area", "set", "tool", "if_revision", "timeout_ms", "speed_percent"],
            };
            if object.keys().any(|key| !allowed.contains(&key.as_str())) { return Err("invalid_args".into()); }
            let timeout_ms = match args.get("timeout_ms") {
                Some(value) => value.as_u64().ok_or("invalid_args")?, None => 10000,
            };
            let speed = args.get("speed_percent").map(|value| value.as_u64().filter(|v| (10..=400).contains(v)).ok_or("invalid_args")).transpose()?;
            if speed.is_some() && ["state", "wait", "stop", "settings_read", "tools_read"].contains(&args.get("intent").and_then(Value::as_str).unwrap_or("")) { return Err("invalid_args".into()); }
            let if_revision = args.get("if_revision").map(|value| value.as_u64().ok_or("invalid_args")).transpose()?;
            let name = match tool_name {
                "gui_state" => "state", "gui_wait" => "wait", _ => args.get("intent").and_then(Value::as_str).ok_or("invalid_args")?,
            };
            if tool_name == "gui_run" && !["show_view", "navigate", "refresh", "select", "connect", "disconnect", "stop", "settings_open", "settings_read", "settings_update", "settings_close", "tools_open", "tools_read", "tools_close", "aerosync_open", "aerosync_compare", "aerosync_close"].contains(&name) {
                return Err("unsupported_intent".into());
            }
            let gui_target = if tool_name == "gui_run" {
                crate::ai_tool_owner::gui_run_target(&state, args, ctx.gui_target()).await?
            } else { None };
            let parameters: serde_json::Map<String, Value> = object.iter()
                .filter(|(key, _)| !["intent", "timeout_ms", "if_revision", "speed_percent"].contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone())).collect();
            crate::gui_controller::request_intent(&app, name, Value::Object(parameters), timeout_ms, if_revision, ctx.session_id(), speed, gui_target).await
        }
        "set_theme" => {

            let theme = get_str_s(args, "theme")?;
            let valid_themes = ["light", "dark", "tokyo", "cyber"];
            if !valid_themes.contains(&theme.as_str()) {
                return Err(format!(
                    "Invalid theme '{}'. Valid themes: {}",
                    theme,
                    valid_themes.join(", ")
                ));
            }
            app.emit("ai-set-theme", json!({ "theme": theme }))
                .map_err(|e| format!("Failed to emit theme event: {}", e))?;
            Ok(json!({
                "success": true,
                "theme": theme,
                "message": format!("Theme changed to '{}'", theme)
            }))

        }
        "app_info" => {

            let version = env!("CARGO_PKG_VERSION");
            let os = std::env::consts::OS;
            let arch = std::env::consts::ARCH;

            let has_prov = has_provider(&state).await;
            let has_ftp_conn = has_ftp(&app_state).await;

            let mut info = json!({
                "version": version,
                "platform": os,
                "arch": arch,
                "connected": has_prov || has_ftp_conn,
                "connection_type": if has_prov { "provider" } else if has_ftp_conn { "ftp" } else { "none" },
            });

            if let Some(ref local_path) = context_local_path {
                info["current_local_path"] = json!(local_path);
            }

            Ok(info)

        }
        "sync_control" => {

            let action = get_str_s(args, "action")?;
            match action.as_str() {
                "status" => {
                    let running =
                        crate::BACKGROUND_SYNC_RUNNING.load(std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({
                        "success": true,
                        "sync_running": running,
                        "message": if running { "Background sync is running" } else { "Background sync is not running" }
                    }))
                }
                "start" => {
                    app.emit("ai-sync-control", json!({ "action": "start" }))
                        .map_err(|e| format!("Failed to emit sync control event: {}", e))?;
                    Ok(json!({
                        "success": true,
                        "message": "Background sync start requested"
                    }))
                }
                "stop" => {
                    app.emit("ai-sync-control", json!({ "action": "stop" }))
                        .map_err(|e| format!("Failed to emit sync control event: {}", e))?;
                    Ok(json!({
                        "success": true,
                        "message": "Background sync stop requested"
                    }))
                }
                _ => Err(format!(
                    "Invalid sync action '{}'. Use: start, stop, status",
                    action
                )),
            }

        }
        "vault_peek" => {

            let path = resolve_local_path(&get_str_s(args, "path")?, context_local_path.as_deref());
            validate_path(&path, "path")?;

            let p = std::path::Path::new(&path);
            if !p.exists() {
                return Err(format!("Vault file not found: {}", path));
            }
            if !path.ends_with(".aerovault") {
                return Err("File is not an AeroVault container (.aerovault)".to_string());
            }

            let info = crate::aerovault_v2::vault_v2_peek(path).await?;
            Ok(info)

        }
        "cross_profile_transfer" => {

            use crate::cross_profile_transfer::{
                plan_transfer, CrossProfileTransferRequest,
            };

            let source_server_query = get_str_s(args, "source_server")?;
            let dest_server_query = get_str_s(args, "dest_server")?;
            let source_path = get_str_s(args, "source_path")?;
            let dest_path = get_str_s(args, "dest_path")?;
            let recursive = args
                .get("recursive")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let skip_existing = args
                .get("skip_existing")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let dry_run = args
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            validate_remote_path(&source_path, "source_path")?;
            validate_remote_path(&dest_path, "dest_path")?;

            let servers = load_saved_servers()?;
            // An approved call names each profile by id: it is opened only while
            // it still connects where it did at the approval, as in
            // `aeroftp_transfer`.
            let source_expected = ctx.approved_identity(&source_server_query);
            let dest_expected = ctx.approved_identity(&dest_server_query);
            let source_server =
                resolve_approved_server(&servers, &source_server_query, source_expected)?;
            let dest_server = resolve_approved_server(&servers, &dest_server_query, dest_expected)?;

            if source_server.id == dest_server.id {
                return Err("Source and destination must be different servers".to_string());
            }

            let (mut source_provider, mut dest_provider) = open_copy_pair(
                (&source_server, source_expected),
                (&dest_server, dest_expected),
            )
            .await?;

            let request = CrossProfileTransferRequest {
                source_profile: source_server.name.clone(),
                dest_profile: dest_server.name.clone(),
                source_path,
                dest_path,
                recursive,
                dry_run,
                skip_existing,
            };

            let plan_result =
                plan_transfer(source_provider.as_mut(), dest_provider.as_mut(), &request).await;
            // The copy goes on over the connections it was planned with: opened
            // again, one could show another folder of the same account.
            if dry_run || plan_result.is_err() {
                if let Err(err) = source_provider.disconnect().await {
                    eprintln!(
                        "ai_tools: failed to disconnect source provider after planning: {}",
                        err
                    );
                }
                if let Err(err) = dest_provider.disconnect().await {
                    eprintln!(
                        "ai_tools: failed to disconnect destination provider after planning: {}",
                        err
                    );
                }
            }
            let plan = plan_result.map_err(|e| format!("Planning failed: {}", e))?;

            if dry_run {
                return Ok(json!({
                    "dry_run": true,
                    "source": source_server.name,
                    "destination": dest_server.name,
                    "total_files": plan.total_files,
                    "total_bytes": plan.total_bytes,
                    "directories": plan.directories,
                    "entries": plan.entries.iter().map(|e| json!({
                        "source": e.source_path,
                        "dest": e.dest_path,
                        "size": e.size,
                    })).collect::<Vec<_>>(),
                }));
            }

            // Execute
            let directories_result = crate::cross_profile_transfer::ensure_planned_directories(
                dest_provider.as_mut(), &plan.directories,
                || ctx.cancel_token().is_some_and(|token| token.is_cancelled()),
            ).await;
            if let Err(error) = directories_result {
                let _ = source_provider.disconnect().await;
                let _ = dest_provider.disconnect().await;
                return Err(error.to_string());
            }
            execute_cross_profile_entries_with(
                source_provider.as_mut(),
                dest_provider.as_mut(),
                &plan.entries,
                &source_server.name,
                &dest_server.name,
                skip_existing,
            )
            .await

        }
        "preview_edit" => {

            let path = get_str_s(args, "path")?;
            let find = get_str_s(args, "find")?;
            let replace = get_str_s(args, "replace")?;
            let replace_all = args
                .get("replace_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let remote = args
                .get("remote")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            validate_path(&path, "path")?;

            const MAX_PREVIEW_BYTES: usize = 100 * 1024; // 100KB

            let mut content = if remote {
                guard_no_raw_crypt_write(&state, "preview_edit (remote)", &[&path])?;
                let bytes = download_from_provider(&state, &app_state, &path).await?;
                if bytes.len() > MAX_PREVIEW_BYTES {
                    return Ok(json!({
                        "success": false,
                        "message": "File too large for preview (max 100KB)",
                    }));
                }
                String::from_utf8(bytes).map_err(|_| "File is not valid UTF-8 text".to_string())?
            } else {
                let meta =
                    std::fs::metadata(&path).map_err(|e| format!("Failed to stat file: {}", e))?;
                if meta.len() as usize > MAX_PREVIEW_BYTES {
                    return Ok(json!({
                        "success": false,
                        "message": "File too large for preview (max 100KB)",
                    }));
                }
                std::fs::read_to_string(&path).map_err(|e| format!("Failed to read file: {}", e))?
            };

            // Strip UTF-8 BOM if present
            if content.starts_with('\u{FEFF}') {
                content = content.strip_prefix('\u{FEFF}').unwrap().to_string();
            }

            let occurrences = content.matches(&find).count();
            if occurrences == 0 {
                return Ok(json!({
                    "success": false,
                    "message": "String not found in file",
                    "occurrences": 0,
                }));
            }

            let modified_content = if replace_all {
                content.replace(&find, &replace)
            } else {
                content.replacen(&find, &replace, 1)
            };

            let replaced = if replace_all { occurrences } else { 1 };
            Ok(json!({
                "success": true,
                "original": content,
                "modified": modified_content,
                "occurrences": occurrences,
                "replaced": replaced,
            }))

        }
        "hash_file" => {

            let path = get_str_s(args, "path")?;
            let algorithm = get_str_opt(args, "algorithm").unwrap_or_else(|| "sha256".to_string());
            validate_path(&path, "path")?;

            let p = std::path::Path::new(&path);
            if !p.is_file() {
                return Err(format!("Path is not a file: {}", path));
            }

            // Delegate to existing cyber_tools::hash_file (default classic digest length)
            let hash =
                crate::cyber_tools::hash_file(path.clone(), algorithm.clone(), None, None, None).await?;

            Ok(json!({
                "path": path,
                "algorithm": algorithm,
                "hash": hash,
            }))

        }
        "generate_transfer_plan" => {

            let direction = get_str_s(args, "direction")?;
            let destination = get_str_s(args, "destination")?;
            let sources = get_str_array_s(args, "paths")?;
            if sources.is_empty() {
                return Err("'paths' must contain at least one source".to_string());
            }

            let mut warnings: Vec<String> = Vec::new();
            let mut operations: Vec<Value> = Vec::new();

            match direction.as_str() {
                "upload" => {
                    validate_path(&destination, "destination")?;
                    let mkdir_id = format!("plan_{}_mkdir_remote", uuid::Uuid::new_v4());
                    operations.push(json!({
                        "id": mkdir_id,
                        "toolName": "remote_mkdir",
                        "title": format!("Ensure remote directory {} exists", destination),
                        "description": "Create the destination directory on the remote server if needed.",
                        "category": "prepare",
                        "dangerLevel": "medium",
                        "args": { "path": destination.clone() },
                        "dependsOn": [],
                    }));

                    for raw_source in &sources {
                        let resolved_source =
                            resolve_local_path(raw_source, context_local_path.as_deref());
                        validate_path(&resolved_source, "path")?;
                        let source_path = std::path::Path::new(&resolved_source);
                        if !source_path.exists() {
                            warnings
                                .push(format!("Skipped missing local path: {}", resolved_source));
                            continue;
                        }

                        if source_path.is_dir() {
                            operations.push(json!({
                                "id": format!("plan_{}_upload_dir", uuid::Uuid::new_v4()),
                                "toolName": "upload_files",
                                "title": format!("Upload directory {}", resolved_source),
                                "description": format!("Recursively upload {} into {}.", resolved_source, destination),
                                "category": "upload",
                                "dangerLevel": "medium",
                                "args": {
                                    "paths": [resolved_source],
                                    "remote_dir": destination.clone(),
                                },
                                "dependsOn": [mkdir_id.clone()],
                            }));
                        } else if let Some(file_name) = path_basename(&resolved_source) {
                            operations.push(json!({
                                "id": format!("plan_{}_upload_file", uuid::Uuid::new_v4()),
                                "toolName": "remote_upload",
                                "title": format!("Upload {}", file_name),
                                "description": format!("Upload {} to {}.", resolved_source, join_remote_path(&destination, &file_name)),
                                "category": "upload",
                                "dangerLevel": "medium",
                                "args": {
                                    "local_path": resolved_source,
                                    "remote_path": join_remote_path(&destination, &file_name),
                                },
                                "dependsOn": [mkdir_id.clone()],
                            }));
                        }
                    }
                }
                "download" => {
                    let resolved_destination =
                        resolve_local_path(&destination, context_local_path.as_deref());
                    validate_path(&resolved_destination, "destination")?;
                    let mkdir_id = format!("plan_{}_mkdir_local", uuid::Uuid::new_v4());
                    operations.push(json!({
                        "id": mkdir_id,
                        "toolName": "local_mkdir",
                        "title": format!("Ensure local directory {} exists", resolved_destination),
                        "description": "Create the destination directory locally if needed.",
                        "category": "prepare",
                        "dangerLevel": "medium",
                        "args": { "path": resolved_destination.clone() },
                        "dependsOn": [],
                    }));

                    for remote_source in &sources {
                        validate_path(remote_source, "path")?;
                        match path_basename(remote_source) {
                            Some(file_name) => {
                                operations.push(json!({
                                    "id": format!("plan_{}_download_file", uuid::Uuid::new_v4()),
                                    "toolName": "remote_download",
                                    "title": format!("Download {}", file_name),
                                    "description": format!("Download {} into {}.", remote_source, resolved_destination),
                                    "category": "download",
                                    "dangerLevel": "medium",
                                    "args": {
                                        "remote_path": remote_source,
                                        "local_path": format!("{}/{}", resolved_destination.trim_end_matches('/'), file_name),
                                    },
                                    "dependsOn": [mkdir_id.clone()],
                                }));
                            }
                            None => warnings.push(format!(
                                "Skipped remote source without file name: {}",
                                remote_source
                            )),
                        }
                    }
                }
                _ => {
                    return Err(format!(
                        "Invalid transfer plan direction '{}'. Use 'upload' or 'download'.",
                        direction
                    ))
                }
            }

            let executable_operations = operations
                .iter()
                .filter(|op| {
                    op.get("category").and_then(Value::as_str) != Some("prepare")
                        || operations.len() == 1
                })
                .count();

            Ok(json!({
                "plan_kind": "transfer",
                "direction": direction,
                "destination": destination,
                "source_count": sources.len(),
                "operation_count": operations.len(),
                "executable_operations": executable_operations,
                "warnings": warnings,
                "summary": format!("Prepared {} {} operation(s) for {} source item(s).", operations.len(), direction, sources.len()),
                "operations": operations,
            }))

        }
        "upload_files" => {
            let local_paths: Vec<String> = args
                .get("paths")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .ok_or("Missing 'paths' array parameter")?;
            let remote_dir = get_str_s(args, "remote_dir")?;
            validate_path(&remote_dir, "remote_dir")?;

            let mut uploaded = Vec::new();
            let mut errors = Vec::new();

            // Expand directories into individual file paths (recursive)
            let mut expanded_paths: Vec<(String, String)> = Vec::new(); // (local_path, relative_remote_path)
            for raw_path in &local_paths {
                let local_path = resolve_local_path(raw_path, context_local_path.as_deref());
                let p = std::path::Path::new(&local_path);
                if p.is_dir() {
                    expanded_paths.extend(expand_upload_directory(p)?);
                } else {
                    let filename = p
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "file".to_string());
                    expanded_paths.push((local_path, filename));
                }
            }

            let targets: Vec<String> = expanded_paths
                .iter()
                .map(|(_, rel_path)| upload_target(&remote_dir, rel_path))
                .collect();
            guard_no_raw_crypt_write(&state, "upload_files", &targets)?;

            let total = expanded_paths.len();
            let mut remote = LiveUploadRemote {
                state: state.inner(),
                app_state: app_state.inner(),
            };
            for (idx, (local_path, rel_path)) in expanded_paths.iter().enumerate() {
                let progress = |name: &str| {
                    emit_tool_progress(&app, "upload_files", idx as u32 + 1, total as u32, name)
                };
                upload_one_file(
                    &mut remote,
                    local_path,
                    rel_path,
                    &remote_dir,
                    &progress,
                    &mut uploaded,
                    &mut errors,
                )
                .await?;
            }

            Ok(json!({
                "uploaded": uploaded.len(),
                "failed": errors.len(),
                "files": uploaded,
                "errors": errors,
            }))

        }
        "download_files" => {
            let remote_paths: Vec<String> = args
                .get("paths")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .ok_or("Missing 'paths' array parameter")?;
            guard_no_raw_crypt_write(&state, "download_files", &remote_paths)?;
            let local_dir =
                resolve_local_path(&get_str_s(args, "local_dir")?, context_local_path.as_deref());
            validate_path(&local_dir, "local_dir")?;

            // Ensure local dir exists
            std::fs::create_dir_all(&local_dir)
                .map_err(|e| format!("Failed to create local directory: {}", e))?;

            let mut downloaded = Vec::new();
            let mut errors = Vec::new();
            let total = remote_paths.len();

            for (idx, remote_path) in remote_paths.iter().enumerate() {
                validate_path(remote_path, "path").map_err(|e| e.to_string())?;
                let filename = std::path::Path::new(remote_path)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "file".to_string());
                let local_path = format!("{}/{}", local_dir.trim_end_matches('/'), filename);
                validate_path(&local_path, "local_path")?;

                emit_tool_progress(
                    &app,
                    "download_files",
                    idx as u32 + 1,
                    total as u32,
                    &filename,
                );

                let result = if has_provider(&state).await {
                    let mut provider = state.provider.lock().await;
                    let provider = match provider.as_mut() {
                        Some(p) => p,
                        None => return Err("No active provider connection".into()),
                    };
                    provider
                        .download_checked(remote_path, &local_path, None, None)
                        .await
                        .map_err(|e| e.to_string())
                } else if has_ftp(&app_state).await {
                    let mut manager = app_state.ftp_manager.lock().await;
                    manager
                        .download_file(remote_path, &local_path)
                        .await
                        .map_err(|e| e.to_string())
                } else {
                    Err("Not connected to any server".to_string())
                };

                match result {
                    Ok(_) => downloaded.push(filename),
                    Err(e) => errors.push(json!({ "file": filename, "error": e })),
                }
            }

            Ok(json!({
                "downloaded": downloaded.len(),
                "failed": errors.len(),
                "files": downloaded,
                "errors": errors,
            }))

        }
        "sync_preview" => {
            let local_path = get_str_s(args, "local_path")?;
            let remote_path = get_str_s(args, "remote_path")?;
            guard_no_raw_crypt_write(&state, "sync_preview", &[&remote_path])?;
            validate_path(&local_path, "local_path")?;
            validate_path(&remote_path, "remote_path")?;

            // Collect local files. A protected entry in the folder (the home's
            // `.vault-token`) is not listed or sized, and a remote file under a
            // protected local name is not reported as only remote: neither was
            // compared, which `protected_skipped` and `synced` say.
            let policy = PathPolicy::current();
            let protected_here =
                |name: &str| policy.refuses(&std::path::Path::new(&local_path).join(name));
            let (local_files, protected_local) = list_preview_local_files(&local_path, &policy)?;

            // Collect remote files
            let mut remote_files: std::collections::HashMap<String, u64> = if has_provider(&state).await
            {
                let mut provider = state.provider.lock().await;
                let provider = match provider.as_mut() {
                    Some(p) => p,
                    None => return Err("No active provider connection".into()),
                };
                let entries = provider
                    .list(&remote_path)
                    .await
                    .map_err(|e| e.to_string())?;
                entries
                    .iter()
                    .filter(|e| !e.is_dir)
                    .map(|e| (e.name.clone(), e.size))
                    .collect()
            } else if has_ftp(&app_state).await {
                let mut manager = app_state.ftp_manager.lock().await;
                manager
                    .change_dir(&remote_path)
                    .await
                    .map_err(|e| e.to_string())?;
                let files = manager.list_files().await.map_err(|e| e.to_string())?;
                files
                    .iter()
                    .filter(|f| !f.is_dir)
                    .map(|f| (f.name.clone(), f.size.unwrap_or(0)))
                    .collect()
            } else {
                return Err("Not connected to any server".to_string());
            };

            // A listed name is compared as an entry of `local_path`: an absolute
            // name or one with a separator would make `join` leave that folder,
            // and a protected path there could hide the entry. Such a name is
            // reported as not compared, and the rest of the folder still is.
            let mut not_compared: Vec<String> = remote_files
                .keys()
                .filter(|name| !preview_remote_name_comparable(name))
                .map(|name| name.chars().flat_map(char::escape_debug).collect())
                .collect();
            not_compared.sort();
            remote_files.retain(|name, _| preview_remote_name_comparable(name));

            // Compare
            let mut only_local: Vec<Value> = Vec::new();
            let mut only_remote: Vec<Value> = Vec::new();
            let mut size_diff: Vec<Value> = Vec::new();
            let mut identical: Vec<String> = Vec::new();

            for (name, local_size) in &local_files {
                match remote_files.get(name) {
                    Some(&remote_size) if *local_size == remote_size => {
                        identical.push(name.clone());
                    }
                    Some(&remote_size) => {
                        size_diff.push(json!({
                            "name": name,
                            "local_size": local_size,
                            "remote_size": remote_size,
                        }));
                    }
                    None => {
                        only_local.push(json!({ "name": name, "size": local_size }));
                    }
                }
            }
            // Each protected name counts once, whether it was met locally, on
            // the server, or on both sides.
            let mut protected_skipped = protected_local;
            for (name, remote_size) in &remote_files {
                if !local_files.contains_key(name) {
                    if protected_here(name) {
                        if !std::path::Path::new(&local_path).join(name).exists() {
                            protected_skipped += 1;
                        }
                        continue;
                    }
                    only_remote.push(json!({ "name": name, "size": remote_size }));
                }
            }

            Ok(json!({
                "local_path": local_path,
                "remote_path": remote_path,
                "local_files": local_files.len(),
                "remote_files": remote_files.len(),
                "identical": identical.len(),
                "only_local": only_local,
                "only_remote": only_remote,
                "size_different": size_diff,
                "protected_skipped": protected_skipped,
                "not_compared": not_compared,
                "synced": protected_skipped == 0
                    && not_compared.is_empty()
                    && only_local.is_empty()
                    && only_remote.is_empty()
                    && size_diff.is_empty(),
            }))

        }
        "remote_edit" => {
            let path = get_str_s(args, "path")?;
            guard_no_raw_crypt_write(&state, "remote_edit", &[&path])?;
            let find = get_str_s(args, "find")?;
            let replace = get_str_s(args, "replace")?;
            let replace_all = args
                .get("replace_all")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            validate_path(&path, "path")?;

            // Download file content
            let bytes = download_from_provider(&state, &app_state, &path).await?;

            let mut content =
                String::from_utf8(bytes).map_err(|_| "File is not valid UTF-8 text".to_string())?;

            // Strip UTF-8 BOM if present
            content = content
                .strip_prefix('\u{FEFF}')
                .unwrap_or(&content)
                .to_string();

            let occurrences = content.matches(&find).count();
            if occurrences == 0 {
                return Ok(json!({
                    "success": false,
                    "message": "String not found in file",
                    "occurrences": 0,
                }));
            }

            let new_content = if replace_all {
                content.replace(&find, &replace)
            } else {
                content.replacen(&find, &replace, 1)
            };

            // Write back via temp file + upload. The file holds the remote
            // content in clear: it is created private (0600) and new, never
            // through a name someone else could have placed (deep-scan 90).
            let staged = stage_private_temp("aeroftp_", new_content.as_bytes())?;
            let tmp_path = staged_path(&staged)?.to_string();

            let allow_non_atomic = args
                .get("allow_non_atomic")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // What the publish could not keep (a mode `chmod` refused) is
            // reported as a warning, and this call's own go in its answer:
            // the GUI does not show the process queue.
            let warnings = crate::providers::CallWarnings::default();
            let upload_result = if has_provider(&state).await {
                let mut provider = state.provider.lock().await;
                // No early return: the local temporary is removed below
                // whatever happens here.
                // Asked again under the lock: the overlay may have been closed
                // since the file was read.
                let allowed = guard_no_raw_crypt_write(&state, "remote_edit", &[&path]);
                match (allowed, provider.as_mut()) {
                    (Err(refused), _) => Err(refused),
                    (Ok(()), Some(p)) => {
                        let publish =
                            publish_remote_edit(p.as_mut(), &tmp_path, &path, allow_non_atomic);
                        warnings.scope(publish).await
                    }
                    (Ok(()), None) => Err("No active provider connection".to_string()),
                }
            } else if has_ftp(&app_state).await {
                let mut manager = app_state.ftp_manager.lock().await;
                let publish = publish_remote_edit_on_ftp_manager(
                    &mut manager,
                    &tmp_path,
                    &path,
                    allow_non_atomic,
                );
                warnings.scope(publish).await
            } else {
                Err("Not connected".to_string())
            };

            let _ = std::fs::remove_file(&tmp_path);
            upload_result?;

            let replaced = if replace_all { occurrences } else { 1 };
            let mut answer = json!({
                "success": true,
                "message": format!("Replaced {} occurrence(s) in {}", replaced, path),
                "occurrences": occurrences,
                "replaced": replaced,
            });
            let warnings = warnings.take();
            if !warnings.is_empty() {
                answer["warnings"] = json!(warnings);
            }
            Ok(answer)

        }
        _ => Err(tool_name.to_string()),
        }
    }.await;
    match result {
        Ok(v) => Ok(v),
        Err(e) if e == tool_name => Err(ToolError::NotMigrated(e)),
        Err(e) => Err(ToolError::Exec(e)),
    }
}

/// A new private temporary file (0600 where the platform has modes, created
/// with `O_EXCL`) holding `content`. The file is removed when the returned
/// handle is dropped. #1506 Requested 186.
/// The path of a staged temporary as the upload APIs take it. A temp folder
/// whose path is not UTF-8 is reported, instead of handing on an empty or
/// lossily rewritten path that names some other file.
pub(crate) fn staged_path(staged: &tempfile::NamedTempFile) -> Result<&str, String> {
    staged.path().to_str().ok_or_else(|| {
        format!(
            "The temporary folder path is not valid UTF-8: {}",
            staged.path().display()
        )
    })
}

pub(crate) fn stage_private_temp(
    prefix: &str,
    content: &[u8],
) -> Result<tempfile::NamedTempFile, String> {
    let mut staged = tempfile::Builder::new()
        .prefix(prefix)
        .tempfile()
        .map_err(|e| format!("Failed to create temp file: {}", e))?;
    std::io::Write::write_all(staged.as_file_mut(), content)
        .and_then(|()| staged.as_file_mut().sync_all())
        .map_err(|e| format!("Failed to write temp file: {}", e))?;
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::publish_remote_edit;

    /// A staged temporary whose path is not UTF-8 is reported, not handed on as
    /// an empty or lossy path (review of #1528).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_staged_temporary_with_a_non_utf8_path_is_reported() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let odd = dir.path().join(std::ffi::OsStr::from_bytes(b"temp-\xff"));
        std::fs::create_dir(&odd).unwrap();
        let staged = tempfile::Builder::new()
            .prefix("aeroftp_upload_")
            .tempfile_in(&odd)
            .unwrap();
        let err = super::staged_path(&staged).unwrap_err();
        assert!(err.contains("not valid UTF-8"), "{err}");
    }
    use crate::providers::edit_replace_tests::EditFake;

    /// The GUI's `upload_files`, as it runs: every file goes through
    /// `upload_one_file`, which pins its source before any remote side effect
    /// (its parent folders included) and reports every outcome through
    /// `record_upload_outcome`, which reports a source replaced during the
    /// upload as an error (tested in `pinned_source`).
    #[test]
    fn upload_files_sends_every_file_through_upload_one_file() {
        let src = include_str!("gui_tools.rs");
        // The code alone: a comment may name any of the calls checked below.
        let production: String = src[..src.find("#[cfg(test)]").expect("tests")]
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let start = production
            .find("\"upload_files\" => {")
            .expect("upload_files");
        let arm = &production[start..];
        let arm = &arm[..arm[1..]
            .find("\n        \"")
            .map_or(arm.len(), |end| end + 1)];
        assert_eq!(arm.matches("upload_one_file(").count(), 1);
        for direct in [".upload(", ".upload_file(", ".mkdir(", "PinnedSource::pin("] {
            assert!(
                !arm.contains(direct),
                "the arm writes only through upload_one_file: {direct}"
            );
        }
        let one = &production[production
            .find("pub(crate) async fn upload_one_file(")
            .expect("upload_one_file")..];
        let one = &one[..one.find("\n}\n").expect("its end")];
        assert_eq!(one.matches("PinnedSource::pin(").count(), 1);
        assert_eq!(one.matches("record_upload_outcome(").count(), 1);
    }

    /// Records what `upload_one_file` asks of the remote side.
    #[cfg(unix)]
    #[derive(Default)]
    struct RecordingRemote {
        mkdirs: Vec<String>,
        uploads: Vec<(String, String)>,
    }

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl super::UploadRemote for RecordingRemote {
        async fn mkdir(&mut self, path: &str) {
            self.mkdirs.push(path.to_string());
        }
        async fn upload(
            &mut self,
            local: &str,
            remote: &str,
        ) -> Result<Result<(), String>, String> {
            self.uploads.push((local.to_string(), remote.to_string()));
            Ok(Ok(()))
        }
    }

    /// CodeRabbit on #1526: a link under a protected folder that points to a
    /// file outside it is refused, and nothing is done on the remote side for
    /// it, no parent folder and no upload. A plain file next to it goes.
    #[cfg(unix)]
    #[test]
    fn a_refused_source_makes_no_remote_folder_and_no_upload() {
        // Sync, with its own runtime: the HOME lock is never held across an
        // await.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let _env = crate::test_env::lock();
        let dir = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let outside = home.join("outside.txt");
        std::fs::write(&outside, b"sentinel").unwrap();
        let link = home.join(".ssh").join("id_ed25519");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let previous = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);

        let mut remote = RecordingRemote::default();
        let (mut uploaded, mut errors) = (Vec::new(), Vec::new());
        let progress = |_: &str| {};
        let refused = runtime.block_on(super::upload_one_file(
            &mut remote,
            &link.to_string_lossy(),
            "keys/id_ed25519",
            "/up",
            &progress,
            &mut uploaded,
            &mut errors,
        ));
        let sent = runtime.block_on(super::upload_one_file(
            &mut remote,
            &outside.to_string_lossy(),
            "docs/outside.txt",
            "/up",
            &progress,
            &mut uploaded,
            &mut errors,
        ));
        match previous {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }

        refused.unwrap();
        sent.unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0]["file"], "keys/id_ed25519");
        assert_eq!(remote.mkdirs, vec!["/up/docs".to_string()]);
        assert_eq!(remote.uploads.len(), 1);
        assert_eq!(remote.uploads[0].1, "/up/docs/outside.txt");
        assert_eq!(uploaded, vec!["docs/outside.txt".to_string()]);
    }

    /// A listed name that is absolute, holds a separator or is `..` would make
    /// the comparison leave the local folder.
    #[test]
    fn a_sync_preview_compares_only_names_of_one_component() {
        for name in ["/home/u/.ssh/id", "../up", "a/b", "..", "."] {
            assert!(!super::preview_remote_name_comparable(name), "{name}");
        }
        for name in ["notes.txt", ".hidden", "with space", "caf\u{e9}.txt"] {
            assert!(super::preview_remote_name_comparable(name), "{name}");
        }
        // A backslash separates only on Windows.
        assert_eq!(
            super::preview_remote_name_comparable("report\\2026.txt"),
            !cfg!(windows)
        );
    }

    /// `sync_preview` of the home listed the protected files directly in it
    /// with their sizes; it now leaves them out and counts them.
    #[test]
    fn the_sync_preview_listing_leaves_protected_entries_out() {
        let _env = crate::test_env::lock();
        let dir = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(home.join(".vault-token"), b"SECRETWORD").unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join("notes.txt"), b"x").unwrap();
        let previous = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        let listed =
            super::list_preview_local_files(&home.to_string_lossy(), &super::PathPolicy::current());
        match previous {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
        let (files, protected) = listed.unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files["notes.txt"], 1);
        assert_eq!(protected, 2);
    }

    /// A link back to the upload root must not repeat files or escape it.
    #[cfg(unix)]
    #[test]
    fn recursive_upload_skips_ancestor_and_external_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("upload");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("own.txt"), b"own").unwrap();
        std::fs::write(nested.join("child.txt"), b"child").unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(&root, nested.join("ancestor")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("file-link")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("dangling")).unwrap();
        let mut paths: Vec<_> = super::expand_upload_directory(&root)
            .unwrap()
            .into_iter()
            .map(|(_, remote)| remote)
            .collect();
        paths.sort();
        assert_eq!(paths, ["upload/nested/child.txt", "upload/own.txt"]);
    }

    fn staged(text: &[u8]) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        std::fs::write(file.path(), text).expect("stage");
        file
    }

    /// A plain FTP server for the legacy session: one folder `/`, whose
    /// files are `(content, mode)` and whose links point elsewhere. Every
    /// command is logged. PASV data connections carry LIST and STOR.
    mod legacy_ftp {
        use std::collections::{BTreeMap, BTreeSet};
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        #[derive(Default)]
        pub struct Remote {
            pub files: BTreeMap<String, (Vec<u8>, u32)>,
            pub links: BTreeMap<String, String>,
            /// Links whose LIST row carries no ` -> ` target, the way a
            /// dangling link arrives.
            pub bare_links: BTreeSet<String>,
            pub log: Vec<String>,
        }

        fn letters(mode: u32) -> String {
            (0..9)
                .map(|bit| {
                    if mode & (0o400 >> bit) == 0 {
                        '-'
                    } else {
                        ['r', 'w', 'x'][bit % 3]
                    }
                })
                .collect()
        }

        pub async fn serve(remote: Arc<Mutex<Remote>>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                let mut data: Option<TcpListener> = None;
                let mut from = String::new();
                write.write_all(b"220 ready\r\n").await.unwrap();
                while let Ok(Some(line)) = lines.next_line().await {
                    let (cmd, arg) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                    let (cmd, arg) = (cmd.to_uppercase(), arg.trim().to_string());
                    remote.lock().unwrap().log.push(line.clone());
                    let reply = match cmd.as_str() {
                        "USER" => "331 password\r\n".to_string(),
                        "PASS" => "230 in\r\n".to_string(),
                        "PWD" => "257 \"/\"\r\n".to_string(),
                        "CWD" if arg == "/" => "250 ok\r\n".to_string(),
                        "CWD" => "550 no such folder\r\n".to_string(),
                        "PASV" => {
                            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                            let port = listener.local_addr().unwrap().port();
                            data = Some(listener);
                            format!(
                                "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                port / 256,
                                port % 256
                            )
                        }
                        "LIST" => {
                            write.write_all(b"150 listing\r\n").await.unwrap();
                            let (mut socket, _) = data.take().unwrap().accept().await.unwrap();
                            let rows: String = {
                                let r = remote.lock().unwrap();
                                let files = r.files.iter().map(|(p, (c, m))| {
                                    format!(
                                        "-{} 1 u g {} Jan 20 10:00 {}\r\n",
                                        letters(*m),
                                        c.len(),
                                        p.trim_start_matches('/')
                                    )
                                });
                                let links = r.links.iter().map(|(p, t)| {
                                    format!(
                                        "lrwxrwxrwx 1 u g {} Jan 20 10:00 {} -> {}\r\n",
                                        t.len(),
                                        p.trim_start_matches('/'),
                                        t
                                    )
                                });
                                let bare = r.bare_links.iter().map(|p| {
                                    format!(
                                        "lrwxrwxrwx 1 u g 7 Jan 20 10:00 {}\r\n",
                                        p.trim_start_matches('/')
                                    )
                                });
                                files.chain(links).chain(bare).collect()
                            };
                            socket.write_all(rows.as_bytes()).await.unwrap();
                            socket.shutdown().await.unwrap();
                            "226 done\r\n".to_string()
                        }
                        "STOR" => {
                            write.write_all(b"150 send\r\n").await.unwrap();
                            let (mut socket, _) = data.take().unwrap().accept().await.unwrap();
                            let mut body = Vec::new();
                            socket.read_to_end(&mut body).await.unwrap();
                            remote.lock().unwrap().files.insert(arg, (body, 0o644));
                            "226 stored\r\n".to_string()
                        }
                        "SITE" => {
                            let mut words = arg.split_whitespace();
                            let (_, mode, path) = (words.next(), words.next(), words.next());
                            let mode = u32::from_str_radix(mode.unwrap(), 8).unwrap();
                            match remote.lock().unwrap().files.get_mut(path.unwrap()) {
                                Some(file) => {
                                    file.1 = mode;
                                    "200 chmod\r\n".to_string()
                                }
                                None => "550 no such file\r\n".to_string(),
                            }
                        }
                        "RNFR" => {
                            from = arg;
                            "350 go on\r\n".to_string()
                        }
                        "RNTO" => {
                            let mut r = remote.lock().unwrap();
                            match r.files.remove(&from) {
                                Some(file) => {
                                    r.links.remove(&arg);
                                    r.files.insert(arg, file);
                                    "250 renamed\r\n".to_string()
                                }
                                None => "550 no such file\r\n".to_string(),
                            }
                        }
                        "DELE" => {
                            remote.lock().unwrap().files.remove(&arg);
                            "250 deleted\r\n".to_string()
                        }
                        "QUIT" => {
                            let _ = write.write_all(b"221 bye\r\n").await;
                            break;
                        }
                        _ => "200 ok\r\n".to_string(),
                    };
                    write.write_all(reply.as_bytes()).await.unwrap();
                }
            });
            addr
        }
    }

    async fn legacy_session(
        remote: &std::sync::Arc<std::sync::Mutex<legacy_ftp::Remote>>,
    ) -> crate::ftp::FtpManager {
        let addr = legacy_ftp::serve(std::sync::Arc::clone(remote)).await;
        let mut manager = crate::ftp::FtpManager::new();
        manager.connect(&addr).await.unwrap();
        manager.login("u", "p").await.unwrap();
        manager
    }

    /// L17 of the 4.2.1 review: on the legacy FTP session (no provider)
    /// `remote_edit` still stored the new text over the file in place, which
    /// leaves a partial file when the transfer breaks, and dropped the checks
    /// the provider path makes. It now goes through `publish_remote_edit`: a
    /// temporary beside the file, its mode copied, then RNFR/RNTO.
    #[tokio::test]
    async fn remote_edit_on_the_legacy_ftp_session_publishes_a_temporary() {
        let remote = std::sync::Arc::new(std::sync::Mutex::new(legacy_ftp::Remote::default()));
        remote
            .lock()
            .unwrap()
            .files
            .insert("/t.txt".into(), (b"old".to_vec(), 0o600));
        let mut manager = legacy_session(&remote).await;
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();

        super::publish_remote_edit_on_ftp_manager(&mut manager, &local, "/t.txt", false)
            .await
            .expect("edit on the legacy session");

        let r = remote.lock().unwrap();
        assert!(
            !r.log.iter().any(|line| line == "STOR /t.txt"),
            "never a store over the file itself: {:?}",
            r.log
        );
        assert!(
            r.log.iter().any(|line| line == "RNTO /t.txt"),
            "{:?}",
            r.log
        );
        assert_eq!(
            r.files.keys().collect::<Vec<_>>(),
            ["/t.txt"],
            "the temporary is gone"
        );
        assert_eq!(
            r.files["/t.txt"],
            (b"new".to_vec(), 0o600),
            "content and mode"
        );
    }

    /// The replace would put a regular file where the link is: refused
    /// before anything is stored, as on the provider path.
    #[tokio::test]
    async fn remote_edit_on_the_legacy_ftp_session_refuses_a_link() {
        let remote = std::sync::Arc::new(std::sync::Mutex::new(legacy_ftp::Remote::default()));
        remote
            .lock()
            .unwrap()
            .links
            .insert("/t.txt".into(), "real.txt".into());
        let mut manager = legacy_session(&remote).await;
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();

        let outcome =
            super::publish_remote_edit_on_ftp_manager(&mut manager, &local, "/t.txt", false).await;

        let r = remote.lock().unwrap();
        assert!(
            !r.log.iter().any(|line| line.starts_with("STOR")),
            "nothing may be stored over a link: {:?}",
            r.log
        );
        assert!(outcome.unwrap_err().contains("symbolic link"));
    }

    /// The same refusal for a link whose LIST row carries no ` -> ` target:
    /// the adapter derived `is_symlink` from the target, so a dangling link
    /// read as a regular file and the edit staged and replaced through it.
    #[tokio::test]
    async fn remote_edit_on_the_legacy_ftp_session_refuses_a_link_without_a_target() {
        let remote = std::sync::Arc::new(std::sync::Mutex::new(legacy_ftp::Remote::default()));
        remote.lock().unwrap().bare_links.insert("/t.txt".into());
        let mut manager = legacy_session(&remote).await;
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();

        let outcome =
            super::publish_remote_edit_on_ftp_manager(&mut manager, &local, "/t.txt", false).await;

        let r = remote.lock().unwrap();
        assert!(
            !r.log.iter().any(|line| line.starts_with("STOR")),
            "nothing may be stored over a link: {:?}",
            r.log
        );
        assert!(outcome.unwrap_err().contains("symbolic link"));
    }

    /// M2 of the 4.2.1 closeout: the default path asked for an atomic
    /// replace and then uploaded over the file in place, so the answer it
    /// had just checked was never used. It now stages a temporary beside the
    /// file and publishes it with `replace`, as the CLI and MCP edits do.
    #[tokio::test]
    async fn remote_edit_publishes_a_temporary_with_replace() {
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();
        let mut p = EditFake::new(true, false);
        publish_remote_edit(&mut p, &local, "/t.txt", false)
            .await
            .expect("atomic backend");
        assert_eq!(p.uploads.len(), 1, "{:?}", p.uploads);
        assert_ne!(
            p.uploads[0], "/t.txt",
            "never an upload over the file itself"
        );
        assert_eq!(
            p.replaces,
            vec![(p.uploads[0].clone(), "/t.txt".to_string())]
        );
        assert_eq!(p.files.get("/t.txt").map(Vec::as_slice), Some(&b"new"[..]));
        assert_eq!(
            p.files.len(),
            1,
            "the temporary is gone: {:?}",
            p.files.keys()
        );
    }

    /// Without an atomic replace the default refuses before anything is
    /// staged, and names the opt-in only where it can work.
    #[tokio::test]
    async fn remote_edit_refuses_a_backend_without_atomic_replace_before_it_uploads() {
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();
        for sets_aside in [false, true] {
            let mut p = EditFake::new(false, sets_aside);
            let text = publish_remote_edit(&mut p, &local, "/t.txt", false)
                .await
                .unwrap_err();
            assert!(p.uploads.is_empty(), "{:?}", p.uploads);
            assert!(text.contains("Nothing was written"), "{text}");
            assert_eq!(
                text.contains("allow_non_atomic"),
                sets_aside,
                "the opt-in is named exactly where it works: {text}"
            );
            assert_eq!(p.files.get("/t.txt").map(Vec::as_slice), Some(&b"old"[..]));
        }
    }

    /// The opt-in publishes on a set-aside backend and is refused, before
    /// the upload, on one whose replace is its rename.
    #[tokio::test]
    async fn remote_edit_opt_in_is_gated_by_the_set_aside_capability() {
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();

        let mut aside = EditFake::new(false, true);
        publish_remote_edit(&mut aside, &local, "/t.txt", true)
            .await
            .expect("set-aside backend");
        assert_eq!(aside.replaces.len(), 1);
        assert_eq!(
            aside.files.get("/t.txt").map(Vec::as_slice),
            Some(&b"new"[..])
        );

        let mut rename_only = EditFake::new(false, false);
        let text = publish_remote_edit(&mut rename_only, &local, "/t.txt", true)
            .await
            .unwrap_err();
        assert!(
            rename_only.uploads.is_empty() && rename_only.deleted.is_empty(),
            "nothing may be written: uploads {:?}, deleted {:?}",
            rename_only.uploads,
            rename_only.deleted
        );
        assert!(text.contains("Nothing was written"), "{text}");
        assert_eq!(
            rename_only.files.get("/t.txt").map(Vec::as_slice),
            Some(&b"old"[..])
        );
    }

    /// CodeRabbit on #1154: without the opt-in a set-aside backend passes
    /// only where nothing is at the target (the file went away after it was
    /// read), so the publish must be a creation. A file another client wrote
    /// there after that check was set aside and deleted by the replace.
    #[tokio::test]
    async fn remote_edit_without_the_opt_in_leaves_alone_a_file_written_after_its_check() {
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();
        let mut p = EditFake::new(false, true);
        p.files.clear();
        p.appears_on_upload = Some(("/t.txt".to_string(), b"theirs".to_vec()));

        let text = publish_remote_edit(&mut p, &local, "/t.txt", false)
            .await
            .unwrap_err();

        assert!(text.contains("taken"), "{text}");
        assert_eq!(
            p.files.get("/t.txt").map(Vec::as_slice),
            Some(&b"theirs"[..])
        );
        assert!(p.replaces.is_empty(), "{:?}", p.replaces);
        assert_eq!(p.files.len(), 1, "temporary left: {:?}", p.files.keys());
    }

    /// M-A of the 4.2.1 closeout: the upload in place this path made until
    /// 4.2.0 truncated the same file and kept its mode. The replace puts a
    /// new file there, which on SFTP came back with the server default
    /// (a 0600 `.env` became 0644). The mode is copied onto the temporary
    /// before the replace.
    #[tokio::test]
    async fn remote_edit_keeps_the_mode_of_the_file_it_replaces() {
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();
        let mut p = EditFake::new(true, false);
        p.chmod = true;
        p.modes.insert("/t.txt".to_string(), 0o600);

        publish_remote_edit(&mut p, &local, "/t.txt", false)
            .await
            .expect("atomic backend");

        assert_eq!(p.files.get("/t.txt").map(Vec::as_slice), Some(&b"new"[..]));
        assert_eq!(
            p.modes.get("/t.txt").copied(),
            Some(0o600),
            "the edited file must keep its mode, not the server default"
        );
    }

    /// A chmod the server refuses leaves the edit done, and says so.
    #[tokio::test]
    async fn remote_edit_says_which_permissions_it_could_not_keep() {
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();
        let mut p = EditFake::new(true, false);
        p.chmod = true;
        p.chmod_fails_with = Some("permission denied".to_string());
        p.modes.insert("/t.txt".to_string(), 0o600);

        let warnings = crate::providers::CallWarnings::default();
        warnings
            .scope(publish_remote_edit(&mut p, &local, "/t.txt", false))
            .await
            .expect("the edit itself is done");

        assert_eq!(p.files.get("/t.txt").map(Vec::as_slice), Some(&b"new"[..]));
        let taken = warnings.take();
        assert!(
            taken
                .iter()
                .any(|w| w.contains("0600") && w.contains("permission denied")),
            "the warning must name the mode that was not kept and why: {taken:?}"
        );
    }

    /// The replace would put a regular file in the link's place and leave
    /// the file it points to unchanged: a link is refused before anything
    /// is staged, and the refusal names the path to edit instead.
    #[tokio::test]
    async fn remote_edit_refuses_a_symlink_before_it_uploads() {
        let local = staged(b"new");
        let local = local.path().to_string_lossy().to_string();
        let mut p = EditFake::new(true, false);
        p.links.insert("/t.txt".to_string(), "real.txt".to_string());

        let outcome = publish_remote_edit(&mut p, &local, "/t.txt", false).await;

        assert!(
            p.uploads.is_empty() && p.replaces.is_empty(),
            "nothing may be staged over a link: {outcome:?}"
        );
        let text = outcome.unwrap_err();
        assert!(
            text.contains("symbolic link") && text.contains("/real.txt"),
            "{text}"
        );
        assert_eq!(p.files.get("/t.txt").map(Vec::as_slice), Some(&b"old"[..]));
    }

    mod cross_profile_skip_tests {
        use crate::cross_profile_transfer::CrossProfileTransferEntry;
        use crate::providers::{ProviderError, RemoteEntry, StorageProvider};
        use std::collections::HashMap;

        struct GuiProbeProvider {
            stat_errors: HashMap<String, fn() -> ProviderError>,
            existing: HashMap<String, RemoteEntry>,
            uploads: Vec<String>,
            downloads: usize,
            disconnected: bool,
            supports_create_only: bool,
            create_only_conflict: bool,
            create_only_calls: usize,
            fail_download_already_exists: bool,
        }

        impl GuiProbeProvider {
            fn new() -> Self {
                Self {
                    stat_errors: HashMap::new(),
                    existing: HashMap::new(),
                    uploads: Vec::new(),
                    downloads: 0,
                    disconnected: false,
                    supports_create_only: false,
                    create_only_conflict: false,
                    create_only_calls: 0,
                    fail_download_already_exists: false,
                }
            }
        }

        #[async_trait::async_trait]
        impl StorageProvider for GuiProbeProvider {
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
            fn provider_type(&self) -> crate::providers::ProviderType {
                crate::providers::ProviderType::Sftp
            }
            fn display_name(&self) -> String {
                "gui-probe".into()
            }
            async fn connect(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn disconnect(&mut self) -> Result<(), ProviderError> {
                self.disconnected = true;
                Ok(())
            }
            fn is_connected(&self) -> bool {
                !self.disconnected
            }
            async fn list(&mut self, _path: &str) -> Result<Vec<RemoteEntry>, ProviderError> {
                Ok(Vec::new())
            }
            async fn pwd(&mut self) -> Result<String, ProviderError> {
                Ok("/".into())
            }
            async fn cd(&mut self, _path: &str) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn cd_up(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn download(
                &mut self,
                _remote_path: &str,
                local_path: &str,
                _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                self.downloads += 1;
                if self.fail_download_already_exists {
                    return Err(ProviderError::AlreadyExists(
                        "gui source 409 AlreadyExists".into(),
                    ));
                }
                std::fs::write(local_path, b"hello").map_err(ProviderError::IoError)
            }
            async fn download_checked(
                &mut self,
                remote_path: &str,
                local_path: &str,
                _size_hint: Option<u64>,
                on_progress: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                self.download(remote_path, local_path, on_progress).await
            }
            async fn download_to_bytes(
                &mut self,
                _remote_path: &str,
            ) -> Result<Vec<u8>, ProviderError> {
                Ok(b"hello".to_vec())
            }
            async fn upload(
                &mut self,
                _local_path: &str,
                remote_path: &str,
                _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                self.uploads.push(remote_path.to_string());
                Ok(())
            }
            fn supports_upload_if_absent(&self) -> bool {
                self.supports_create_only
            }
            async fn upload_if_absent(
                &mut self,
                _local_path: &str,
                remote_path: &str,
                _progress: Option<Box<dyn Fn(u64, u64) + Send>>,
            ) -> Result<(), ProviderError> {
                self.create_only_calls += 1;
                if self.create_only_conflict {
                    Err(ProviderError::AlreadyExists(remote_path.into()))
                } else {
                    Ok(())
                }
            }
            async fn mkdir(&mut self, _path: &str) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn delete(&mut self, _path: &str) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn rmdir(&mut self, _path: &str) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn rmdir_recursive(&mut self, _path: &str) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn rename(&mut self, _from: &str, _to: &str) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn stat(&mut self, path: &str) -> Result<RemoteEntry, ProviderError> {
                if let Some(make_err) = self.stat_errors.get(path) {
                    return Err(make_err());
                }
                if let Some(existing) = self.existing.get(path) {
                    return Ok(existing.clone());
                }
                if self.uploads.iter().any(|p| p == path) {
                    return Ok(RemoteEntry::file("f".into(), path.into(), 5));
                }
                Err(ProviderError::NotFound(path.into()))
            }
            async fn size(&mut self, path: &str) -> Result<u64, ProviderError> {
                Ok(self.stat(path).await?.size)
            }
            async fn exists(&mut self, _path: &str) -> Result<bool, ProviderError> {
                Ok(true)
            }
            async fn keep_alive(&mut self) -> Result<(), ProviderError> {
                Ok(())
            }
            async fn server_info(&mut self) -> Result<String, ProviderError> {
                Ok("gui-probe".into())
            }
        }

        fn entry(src: &str, dst: &str) -> CrossProfileTransferEntry {
            CrossProfileTransferEntry {
                source_path: src.into(),
                dest_path: dst.into(),
                display_name: dst.rsplit('/').next().unwrap_or(dst).to_string(),
                size: 5,
                modified: None,
                is_dir: false,
            }
        }

        #[tokio::test]
        async fn gui_cross_profile_probe_error_fails_file_and_continues() {
            let entries = vec![
                entry("/src/a.txt", "/dst/a.txt"),
                entry("/src/b.txt", "/dst/b.txt"),
                entry("/src/c.txt", "/dst/c.txt"),
                entry("/src/d.txt", "/dst/d.txt"),
            ];
            let mut src = GuiProbeProvider::new();
            let mut dst = GuiProbeProvider::new();
            dst.stat_errors.insert("/dst/a.txt".into(), || {
                ProviderError::PermissionDenied("gui-acl-denied-exact".into())
            });
            dst.existing.insert(
                "/dst/c.txt".into(),
                RemoteEntry::file("c.txt".into(), "/dst/c.txt".into(), 5),
            );
            dst.stat_errors.insert("/dst/d.txt".into(), || {
                ProviderError::ServerError("gui-server-500-exact".into())
            });

            let result = super::super::execute_cross_profile_entries_with(
                &mut src, &mut dst, &entries, "src-name", "dst-name", true,
            )
            .await
            .expect("per-file probe errors are reported in JSON");

            assert_eq!(result["source"], serde_json::json!("src-name"));
            assert_eq!(result["destination"], serde_json::json!("dst-name"));
            assert_eq!(result["failed"], serde_json::json!(2));
            assert_eq!(result["transferred"], serde_json::json!(1));
            assert_eq!(result["skipped"], serde_json::json!(1));
            let errors = result["errors"].as_array().expect("errors array");
            assert_eq!(errors.len(), 2);
            let e0 = errors[0].as_str().unwrap_or_default();
            assert!(
                e0.contains("a.txt") && e0.contains("gui-acl-denied-exact"),
                "{e0}"
            );
            assert!(e0.contains("/dst/a.txt"), "{e0}");
            let e1 = errors[1].as_str().unwrap_or_default();
            assert!(
                e1.contains("d.txt") && e1.contains("gui-server-500-exact"),
                "{e1}"
            );

            assert_eq!(
                dst.uploads,
                vec!["/dst/b.txt".to_string()],
                "failed probe files never upload; NotFound file does"
            );
            assert_eq!(src.downloads, 1);
            assert!(src.disconnected && dst.disconnected);

            // Control: skip_existing = false ignores probe failures and copies.
            let mut src2 = GuiProbeProvider::new();
            let mut dst2 = GuiProbeProvider::new();
            let result2 = super::super::execute_cross_profile_entries_with(
                &mut src2, &mut dst2, &entries, "src-name", "dst-name", false,
            )
            .await
            .expect("skip_existing false copies without probing");
            assert_eq!(result2["transferred"], serde_json::json!(4));
            assert_eq!(result2["failed"], serde_json::json!(0));
            assert_eq!(dst2.uploads.len(), 4);
        }

        #[tokio::test]
        async fn gui_cross_profile_create_only_conflict_skips_without_overwrite() {
            let entries = vec![
                entry("/src/a.txt", "/dst/a.txt"),
                entry("/src/b.txt", "/dst/b.txt"),
            ];
            let mut src = GuiProbeProvider::new();
            let mut dst = GuiProbeProvider::new();
            dst.stat_errors.insert("/dst/a.txt".into(), || {
                ProviderError::NotSupported("cannot prove absence".into())
            });
            dst.supports_create_only = true;
            dst.create_only_conflict = true;

            let result = super::super::execute_cross_profile_entries_with(
                &mut src, &mut dst, &entries, "src-name", "dst-name", true,
            )
            .await
            .expect("create-only conflict is a skip");

            assert_eq!(result["skipped"], serde_json::json!(1));
            assert_eq!(result["transferred"], serde_json::json!(1));
            assert_eq!(result["failed"], serde_json::json!(0));
            assert_eq!(dst.create_only_calls, 1);
            assert_eq!(
                dst.uploads,
                vec!["/dst/b.txt".to_string()],
                "zero overwriting upload calls for the conflicted file"
            );
        }

        #[tokio::test]
        async fn gui_cross_profile_source_already_exists_fails_cleanly() {
            let entries = vec![entry("/src/a.txt", "/dst/a.txt")];
            let mut src = GuiProbeProvider::new();
            src.fail_download_already_exists = true;
            let mut dst = GuiProbeProvider::new();
            dst.stat_errors.insert("/dst/a.txt".into(), || {
                ProviderError::NotSupported("cannot prove absence".into())
            });
            dst.supports_create_only = true;

            let result = super::super::execute_cross_profile_entries_with(
                &mut src, &mut dst, &entries, "src-name", "dst-name", true,
            )
            .await
            .expect("source failure recorded per file");

            assert_eq!(result["failed"], serde_json::json!(1));
            assert_eq!(result["skipped"], serde_json::json!(0));
            assert_eq!(result["transferred"], serde_json::json!(0));
            let errors = result["errors"].as_array().expect("errors array");
            let msg = errors[0].as_str().unwrap_or_default();
            assert!(msg.contains("gui source 409 AlreadyExists"), "{msg}");
            assert!(dst.uploads.is_empty(), "upload never called");
            assert_eq!(dst.create_only_calls, 0, "upload_if_absent never called");
        }
    }
}

/// Deep-scan 90, 96: the staged plaintext is private and goes away with
/// its handle.
#[cfg(all(test, unix))]
mod private_temp_tests {
    #[test]
    fn a_staged_temporary_is_private_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let staged = super::stage_private_temp("aeroftp_test_", b"secret").unwrap();
        let path = staged.path().to_path_buf();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mode {mode:o}");
        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        drop(staged);
        assert!(!path.exists());
    }
}
