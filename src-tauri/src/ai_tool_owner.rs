//! What ties an AeroAgent call to the account and the connection of its turn.
//!
//! The agent's tools reach the open connection without going through the GUI
//! commands, so the check those commands make has to be made here: the page
//! reads the target when the user sends the message, every call of the turn
//! carries it, and a call that would use the open connection runs only while
//! that target is still the live one and its owner still holds.
// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::provider_commands::{ProviderState, CONNECTION_CHANGED_MARKER};
use serde_json::Value;
use std::future::Future;

/// When a tool works on the connection open in the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionUse {
    /// Local files, the app itself, or a connection of its own.
    Never,
    /// Unless `server` names a saved profile, which gets its own connection.
    WithoutServer,
    /// Only with `remote: true`.
    WhenRemote,
    Always,
}

/// How each tool of `ALLOWED_TOOLS` uses the open connection. `None` is a tool
/// nobody classified: it is held to the target like one that always uses it,
/// and `every_allowed_tool_says_how_it_uses_the_connection` fails.
pub(crate) fn connection_use(tool_name: &str) -> Option<ConnectionUse> {
    Some(match tool_name {
        "remote_list"
        | "remote_read"
        | "remote_upload"
        | "remote_download"
        | "remote_delete"
        | "remote_rename"
        | "remote_mkdir"
        | "remote_search"
        | "remote_info"
        | "remote_hashsum"
        | "remote_head"
        | "remote_tail"
        | "remote_tree"
        | "remote_storage_quota"
        | "remote_sync_doctor"
        | "remote_reconcile"
        | "remote_speed"
        | "remote_touch"
        | "remote_cleanup"
        | "remote_dedupe"
        | "remote_versions"
        | "remote_trash"
        | "server_exec" => ConnectionUse::WithoutServer,
        // `remote_edit` of the window ignores `server`.
        "remote_edit" | "upload_files" | "download_files" | "sync_preview" => ConnectionUse::Always,
        "preview_edit" => ConnectionUse::WhenRemote,
        // `gui_run` can connect and disconnect: the page does it under the
        // write side of the gate a target is pinned with, so a pin held here
        // would make the two wait for each other. The intents that work on
        // the open connection are held to it by `gui_run_target`.
        "gui_state" | "gui_wait" | "gui_run" => ConnectionUse::Never,
        // Two saved profiles, or one, each on a connection of its own.
        "server_list_saved" | "cross_profile_transfer" | "aeroftp_benchmark" => {
            ConnectionUse::Never
        }
        // Says whether something is connected, not to what.
        "app_info" => ConnectionUse::Never,
        "local_list"
        | "local_read"
        | "local_write"
        | "local_mkdir"
        | "local_delete"
        | "local_rename"
        | "local_search"
        | "local_edit"
        | "local_move_files"
        | "local_batch_rename"
        | "local_copy_files"
        | "local_trash"
        | "local_file_info"
        | "local_disk_usage"
        | "local_find_duplicates"
        | "local_grep"
        | "local_head"
        | "local_tail"
        | "local_stat_batch"
        | "local_diff"
        | "local_tree"
        | "generate_transfer_plan"
        | "archive_compress"
        | "archive_decompress"
        | "rag_index"
        | "rag_search"
        | "agent_memory_write"
        | "hash_file"
        | "coding_checkpoint_create"
        | "coding_checkpoint_restore"
        | "coding_apply_patch"
        | "coding_git_status"
        | "coding_git_diff"
        | "coding_git_stage"
        | "coding_git_commit"
        | "coding_git_log"
        | "coding_git_show"
        | "coding_run_checks"
        | "coding_verify"
        | "coding_diagnostics"
        | "coding_search"
        | "clipboard_read"
        | "clipboard_write"
        | "set_theme"
        | "sync_control"
        | "vault_peek"
        | "shell_execute"
        | "aeroftp_correct_gen"
        | "aeroftp_correct_verify"
        | "aeroftp_correct_repair"
        | "aeroftp_transfer_stats" => ConnectionUse::Never,
        _ => return None,
    })
}

/// Whether this call would work on the connection open in the window.
pub(crate) fn uses_open_connection(tool_name: &str, args: &Value) -> bool {
    match connection_use(tool_name) {
        Some(ConnectionUse::Never) => false,
        // As `TauriToolCtx::remote_backend` reads it: blank is no server.
        Some(ConnectionUse::WithoutServer) => args
            .get("server")
            .and_then(Value::as_str)
            .is_none_or(|server| server.trim().is_empty()),
        Some(ConnectionUse::WhenRemote) => {
            args.get("remote").and_then(Value::as_bool) == Some(true)
        }
        Some(ConnectionUse::Always) | None => true,
    }
}

/// Run `tool` on the connection its turn started on. The target stays pinned
/// until the tool ends, as it does for a GUI transfer: a disconnect waits for
/// it as long as it waits for one, and Stop drops both. A lock of the app does
/// not take the gate, so it never waits.
///
/// Nothing `tool` awaits may take the gate again: with a disconnect waiting
/// between the two, neither would go on.
pub(crate) async fn run_on_turn_target<T>(
    state: &ProviderState,
    tool_name: &str,
    args: &Value,
    expected_gui_target: Option<u64>,
    tool: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let _target = if uses_open_connection(tool_name, args) {
        if expected_gui_target.is_none() {
            return Err(no_target());
        }
        state.pin_gui_target(expected_gui_target).await?
    } else {
        None
    };
    tool.await
}

/// Whether this `gui_run` works on the connection open in the window. The
/// GUI commands check a target only when the page names one, so the page has
/// to be told the turn's for these.
fn gui_run_uses_open_connection(args: &Value) -> bool {
    let arg = |name: &str| args.get(name).and_then(Value::as_str);
    match arg("intent") {
        Some("navigate" | "refresh") => arg("panel") == Some("remote"),
        Some("disconnect") => true,
        // `connect` replaces the connection whatever it is, the others work
        // on the page. `aerosync_compare`: see `gui_run_target`.
        _ => false,
    }
}

/// The target a `gui_run` goes to the page with, when it works on the open
/// connection: refused here if it is missing, no longer the live one or its
/// owner's no more, and named by the page to the commands it calls, since the
/// connection can still change before it gets there.
pub(crate) async fn gui_run_target(
    state: &ProviderState,
    args: &Value,
    expected_gui_target: Option<u64>,
) -> Result<Option<u64>, String> {
    // Which two sides it compares is known to the page alone. With a remote
    // one it holds the connection to this target and its owner; two local
    // folders need none, also after the turn closed its connection.
    let compare = args.get("intent").and_then(Value::as_str) == Some("aerosync_compare");
    if !compare && !gui_run_uses_open_connection(args) {
        return Ok(None);
    }
    if expected_gui_target.is_none() {
        return Err(no_target());
    }
    if compare {
        return Ok(expected_gui_target);
    }
    // Checked, not kept: see `connection_use`.
    drop(state.pin_gui_target(expected_gui_target).await?);
    Ok(expected_gui_target)
}

fn no_target() -> String {
    format!(
        "{CONNECTION_CHANGED_MARKER}: the call does not say which connection it is for; nothing was done"
    )
}

/// The session an approval belongs to: the chat, under the account selected
/// now. The revision moves on every change of the selected account and on
/// nothing else, so what one account allowed "for this chat" is not there for
/// another, nor for the first one after a switch away and back.
pub(crate) fn approval_session(session_id: Option<&str>) -> Result<String, String> {
    let account =
        crate::credential_store::off_async_worker(crate::user_partitions::gui_account_snapshot)?;
    Ok(format!(
        "{}\u{0}{}",
        crate::ai_tools::cache_session_key(session_id),
        account.selection_key()
    ))
}

/// Whether a request of [`approval_session`] can still be put to the user:
/// the account it was made under is the one in use, and is not locked. Read
/// from the database, so a change made by another process counts too.
pub(crate) fn approval_can_be_asked(session_key: &str) -> Result<bool, String> {
    let now =
        crate::credential_store::off_async_worker(crate::user_partitions::unlocked_selection_key)?;
    let made_under = session_key.rsplit_once('\u{0}').map(|(_, account)| account);
    Ok(now.is_some() && now.as_deref() == made_under)
}

#[cfg(test)]
mod tests;
