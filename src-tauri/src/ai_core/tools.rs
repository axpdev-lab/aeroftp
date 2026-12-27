//! Core tool dispatcher condiviso GUI + CLI + MCP: **Gate 1** (infrastruttura pura).
//!
//! Questo modulo è la base del piano T3 descritto in
//! `docs/dev/roadmap/APPENDIX-C-Y-D/APPENDIX-C/tasks/2026-04-21_Piano_T3_Core_Tool_Engine.md`.
//!
//! Gate 1 crea i tipi + il dispatcher skeleton senza toccare i 3
//! dispatcher esistenti (`execute_ai_tool` GUI, `execute_cli_tool` CLI,
//! `mcp::tools::execute_tool`). Gate 2 (per-area migration) e Gate 3
//! (deprecazione vecchi dispatcher) restano aperti.
//!
//! Design note: `Surfaces` via wrapper `u8` invece di `bitflags`:
//! evitiamo una nuova dep Cargo in Gate 1. L'ergonomia (`contains`,
//! `insert`, `remove`, `|`) è replicata manualmente; quando il piano
//! approda in Gate 2 si potrà valutare se passare a `bitflags` per
//! avere `Debug` / `Display` automatici.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use serde_json::{json, Value};
use std::sync::{Arc, LazyLock};

use crate::ai_core::agent_tools;
use crate::ai_core::coding_tools;
use crate::ai_core::correct_tools;
use crate::ai_core::local_tools;
use crate::ai_core::remote_tools;
use crate::ai_core::system_tools;
use crate::ai_core::{CredentialProvider, EventSink, RemoteBackend};

/// Coarse-grained approval gate. Maps 1:1 a `mcp::tools::RateCategory`
/// (ReadOnly ↔ ReadOnly, Mutative ↔ Medium, Destructive ↔ High);
/// `Safe` aggiunge una classe nuova per i tool che non richiedono
/// neanche rate limiting (es. `clipboard_read`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DangerLevel {
    Safe,
    ReadOnly,
    Medium,
    High,
}

/// Bitmask delle surface su cui un tool è disponibile. Usiamo un
/// wrapper manuale su `u8` per evitare la dep `bitflags`. Semantica
/// identica a un bitflags normale: `contains`, `insert`, `remove`,
/// `|`, `empty`, `all`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Surfaces(u8);

impl Surfaces {
    pub const GUI: Self = Self(1 << 0);
    pub const CLI: Self = Self(1 << 1);
    pub const MCP: Self = Self(1 << 2);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn all() -> Self {
        Self(Self::GUI.0 | Self::CLI.0 | Self::MCP.0)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

impl std::ops::BitOr for Surfaces {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Surfaces {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Definizione uniforme di un tool. Single source of truth che
/// sostituirà `ALLOWED_TOOLS` (GUI), `tool_definitions()` (CLI) e
/// `McpToolDef` (MCP) in Gate 2.
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub danger: DangerLevel,
    pub surfaces: Surfaces,
}

/// Contesto per-surface passato al dispatcher. Ogni surface fornisce
/// una propria impl (`TauriToolCtx`, `CliToolCtx`, `McpToolCtx`);
/// il dispatcher non conosce Tauri, libc o ssh2: vede solo i trait.
///
/// I default method mantengono `context_local_path` / `approval_grant_id`
/// / `extreme_mode` opzionali: il CLI oggi non propaga alcuni di questi
/// campi, e restituire `None` / `false` conserva il comportamento pre-T3.
#[async_trait::async_trait]
pub trait ToolCtx: Send + Sync {
    fn event_sink(&self) -> &dyn EventSink;
    fn credentials(&self) -> &dyn CredentialProvider;
    async fn remote_backend(&self, server_id: &str) -> Result<Arc<dyn RemoteBackend>, String>;
    fn context_local_path(&self) -> Option<&str> {
        None
    }
    fn approval_grant_id(&self) -> Option<&str> {
        None
    }
    /// The connection identity the call was approved for, when `profile_id`
    /// is a saved profile it changes ([`approve_change_targets`]): a tool
    /// that opens that profile itself (a transfer) reaches it by this id only
    /// and only while it still connects there. `None` for a call approved
    /// for nothing.
    fn approved_identity(&self, _profile_id: &str) -> Option<&str> {
        None
    }
    fn session_id(&self) -> Option<&str> {
        None
    }
    /// The open connection the chat turn of this call started on.
    fn gui_target(&self) -> Option<u64> {
        None
    }
    fn tauri_app_handle(&self) -> Option<tauri::AppHandle> {
        None
    }
    fn extreme_mode(&self) -> bool {
        false
    }
    /// The token that stops this call's turn (4.2.1 review, M9). `None` on a
    /// surface without one; a set token is checked by [`dispatch_tool`]
    /// before the tool starts and by the long-running tools between their
    /// items, through [`check_cancelled`].
    fn cancel_token(&self) -> Option<&tokio_util::sync::CancellationToken> {
        None
    }
    /// La surface di questo contesto. Usata dal dispatcher per filtrare
    /// tool non disponibili su questa surface (es. `aeroftp_*` MCP-only
    /// chiamato da GUI → `ToolError::NotOnSurface`).
    fn surface(&self) -> Surfaces;
}

/// The text of [`ToolError::Cancelled`], what the chat shows for a tool the
/// user stopped.
pub const CANCELLED: &str = "Tool cancelled: the turn was stopped";

/// The cancel point of a tool: `Err(Cancelled)` once the turn's token is
/// flipped, `Ok` on a context without a token. Called before a tool starts and
/// by the long-running tools between their items, so Stop ends an upload of
/// many files after the current one instead of after the last.
pub fn check_cancelled(ctx: &dyn ToolCtx) -> Result<(), ToolError> {
    match ctx.cancel_token() {
        Some(token) if token.is_cancelled() => Err(ToolError::Cancelled),
        _ => Ok(()),
    }
}

/// Run a tool's blocking step on the blocking pool unless the turn was
/// stopped before the step starts: Stop drops the waiting future, and a
/// queued closure would otherwise run later. A step that has started runs
/// to its end (it cannot be interrupted).
pub async fn run_blocking_unless_cancelled<T: Send + 'static>(
    cancel: Option<tokio_util::sync::CancellationToken>,
    step: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    tokio::task::spawn_blocking(move || {
        if cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
            return Err(ToolError::Cancelled);
        }
        step()
    })
    .await
    .map_err(|e| ToolError::Exec(format!("Blocking task failed: {e}")))?
}

/// Errori del dispatcher. `thiserror` già presente in Cargo.
#[derive(thiserror::Error, Debug)]
pub enum ToolError {
    #[error("unknown tool: {0}")]
    Unknown(String),
    #[error("tool {tool} not available on surface {surface:?}")]
    NotOnSurface { tool: String, surface: Surfaces },
    #[error("invalid args for {tool}: {reason}")]
    InvalidArgs { tool: String, reason: String },
    #[error("execution failed: {0}")]
    Exec(String),
    #[error("denied: {0}")]
    Denied(String),
    /// The turn the tool ran for was stopped (M9): the tool did not start, or
    /// stopped between two of its items. What it had done stays done.
    #[error("{CANCELLED}")]
    Cancelled,
    /// Gate 1 marker: la migrazione Gate 2 non ha ancora fornito un
    /// handler per questo tool. Quando arriva un tool in questo ramo,
    /// i dispatcher legacy (GUI/CLI/MCP) restano autoritative.
    #[error("gate1 bridge not yet wired for tool {0}")]
    NotMigrated(String),
}

/// Arguments of `aeroftp_list_servers` and its aliases.
fn list_servers_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name_contains": {"type": "string", "description": "Case-insensitive substring of the profile name"},
            "protocol": {"type": "string", "description": "Only profiles of this protocol, e.g. sftp, ftp, s3"},
            "limit": {"type": "integer", "description": "Max profiles to return (default 200)"},
            "offset": {"type": "integer", "description": "Profiles to skip, for the next page"},
            "include_capabilities": {"type": "boolean"},
        },
        "required": [],
    })
}

/// Builds one [`TOOL_DEFINITIONS`] entry in a stack frame of its own. A
/// debug build gives every `json!` temporary of a function its own stack
/// slot, so the table built in one closure needed a 284 KiB frame (127
/// tools), growing with each tool, on whichever thread first reads it: in
/// the MCP server a tokio worker, whose 2 MiB had to hold the request too.
fn entry(build: impl FnOnce() -> ToolDef) -> ToolDef {
    build()
}

/// Registry canonico. Popolato in Gate 2 per aree (local_*, clipboard_/
/// shell_/archive_, remote_, rag_/memory_). I tool non ancora migrati
/// non compaiono qui e restano gestiti dai dispatcher legacy (arriva
/// `ToolError::Unknown` al call site, che fa fallback).
pub static TOOL_DEFINITIONS: LazyLock<Vec<ToolDef>> = LazyLock::new(|| {
    let local_surfaces = Surfaces::GUI | Surfaces::CLI;
    let remote_surfaces = Surfaces::GUI | Surfaces::CLI | Surfaces::MCP;
    // Schema enums derived from the curated catalogs so the advertised tool
    // surface stays in lockstep with what is actually runnable (no duplicate
    // hand-maintained lists). See coding_checks::check_keys /
    // coding_diagnostics::diagnostics_sources.
    let check_enum: Value = crate::coding_checks::check_keys().into();
    let diagnostics_enum: Value = crate::coding_diagnostics::diagnostics_sources().into();
    vec![
        // ─── Area A: local_* (T3 Gate 2) ─────────────────────────────
        entry(|| ToolDef {
            name: "local_list",
            description: "List entries in a local directory (max 100).",
            input_schema: json!({
                "type": "object",
                "properties": { "path": {"type": "string"} },
                "required": ["path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_read",
            description: "Read first 5 KB of a local text file (max 10 MB).",
            input_schema: json!({
                "type": "object",
                "properties": { "path": {"type": "string"} },
                "required": ["path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_write",
            description: "Write text content to a local file, overwriting if present.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["path", "content"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_mkdir",
            description: "Create a directory (and missing parents) on the local filesystem.",
            input_schema: json!({
                "type": "object",
                "properties": { "path": {"type": "string"} },
                "required": ["path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_delete",
            description: "Delete a local file or directory (recursive). Refuses dangerous paths.",
            input_schema: json!({
                "type": "object",
                "properties": { "path": {"type": "string"} },
                "required": ["path"],
            }),
            danger: DangerLevel::High,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_rename",
            description: "Rename or move a single local file/directory.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "from": {"type": "string"},
                    "to": {"type": "string"},
                },
                "required": ["from", "to"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_search",
            description: "Search a local directory for files matching a glob-like pattern.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "pattern": {"type": "string"},
                },
                "required": ["path", "pattern"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_edit",
            description: "Find & replace inside a local text file (BOM-aware).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "find": {"type": "string"},
                    "replace": {"type": "string"},
                    "replace_all": {"type": "boolean"},
                },
                "required": ["path", "find", "replace"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_move_files",
            description: "Move multiple local files/directories into a destination directory.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "destination": {"type": "string"},
                },
                "required": ["paths", "destination"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_batch_rename",
            description:
                "Batch-rename files via find_replace / add_prefix / add_suffix / sequential modes.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "mode": {"type": "string"},
                    "find": {"type": "string"},
                    "replace": {"type": "string"},
                    "case_sensitive": {"type": "boolean"},
                    "prefix": {"type": "string"},
                    "suffix": {"type": "string"},
                    "base_name": {"type": "string"},
                    "start_number": {"type": "integer"},
                    "padding": {"type": "integer"},
                },
                "required": ["paths", "mode"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_copy_files",
            description: "Copy multiple local files/directories (recursive) into a destination.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "destination": {"type": "string"},
                },
                "required": ["paths", "destination"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_trash",
            description: "Move files/directories to the OS recycle bin (recoverable).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}},
                },
                "required": ["paths"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_file_info",
            description: "Full metadata for a local file or directory (size, perms, MIME, times).",
            input_schema: json!({
                "type": "object",
                "properties": { "path": {"type": "string"} },
                "required": ["path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_disk_usage",
            description: "Recursive disk usage for a local directory (capped at 500k entries).",
            input_schema: json!({
                "type": "object",
                "properties": { "path": {"type": "string"} },
                "required": ["path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "local_find_duplicates",
            description:
                "Find duplicate files. similarity='exact' (default): BLAKE3 via shared engine (unified, no MD5). similarity='non-identical': pHash (raster) / SimHash+MinHash (text) / TLSH (other bytes) via shared engine. distance overrides default thresholds (raster~10, text~3, other~100). min_size applies as lower bound.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "min_size": {"type": "integer"},
                    "similarity": {"type": "string", "enum": ["exact", "non-identical"], "description": "exact (BLAKE3, default) or non-identical (fuzzy engine)"},
                    "distance": {"type": "integer", "description": "Distance threshold override (Hamming or TLSH diff)"}
                },
                "required": ["path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "local_grep",
            description: "Regex search within text files in a directory tree.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "pattern": {"type": "string"},
                    "glob": {"type": "string"},
                    "max_results": {"type": "integer"},
                    "context_lines": {"type": "integer"},
                    "case_sensitive": {"type": "boolean"},
                },
                "required": ["path", "pattern"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_head",
            description: "First N lines of a local text file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "lines": {"type": "integer"},
                },
                "required": ["path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_tail",
            description: "Last N lines of a local text file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "lines": {"type": "integer"},
                },
                "required": ["path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_stat_batch",
            description: "Batch metadata for up to 100 local paths.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}},
                },
                "required": ["paths"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_diff",
            description: "Unified diff between two local text files (max 5 MB each).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path_a": {"type": "string"},
                    "path_b": {"type": "string"},
                    "context_lines": {"type": "integer"},
                },
                "required": ["path_a", "path_b"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "local_tree",
            description: "Unicode tree view of a local directory (max_depth default 3, capped).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "max_depth": {"type": "integer"},
                    "show_hidden": {"type": "boolean"},
                    "glob": {"type": "string"},
                },
                "required": ["path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "coding_checkpoint_create",
            description: "Snapshot explicit workspace files before coding-agent mutations.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "label": {"type": "string"},
                    "anchor_message_id": {"type": "string"},
                    "conversation_anchor": {"type": "string"}
                },
                "required": ["workspace_root", "paths"],
            }),
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "coding_checkpoint_restore",
            description: "Restore files from a workspace checkpoint, optionally as a dry run.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "checkpoint_id": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "dry_run": {"type": "boolean"}
                },
                "required": ["checkpoint_id"],
            }),
            danger: DangerLevel::High,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "coding_apply_patch",
            description: "Dry-run or apply a unified multi-file diff inside a workspace root.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "patch": {"type": "string"},
                    "dry_run": {"type": "boolean"},
                    "checkpoint_label": {"type": "string"},
                    "anchor_message_id": {"type": "string"},
                    "conversation_anchor": {"type": "string"}
                },
                "required": ["workspace_root", "patch"],
            }),
            danger: DangerLevel::High,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "coding_git_status",
            description: "Inspect git branch and working tree status for a coding workspace.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["workspace_root"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "coding_git_diff",
            description: "Inspect unstaged or staged git diff for a coding workspace.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "staged": {"type": "boolean"},
                    "max_bytes": {"type": "integer"}
                },
                "required": ["workspace_root"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "coding_git_stage",
            description: "Stage explicit workspace paths in git, optionally as a dry run.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "dry_run": {"type": "boolean"}
                },
                "required": ["workspace_root", "paths"],
            }),
            danger: DangerLevel::High,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "coding_git_commit",
            description:
                "Create a git commit from the currently staged index, optionally as a dry run.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "message": {"type": "string"},
                    "dry_run": {"type": "boolean"}
                },
                "required": ["workspace_root", "message"],
            }),
            danger: DangerLevel::High,
            surfaces: Surfaces::GUI,
        }),
        entry(|| {
            ToolDef {
            name: "coding_git_log",
            description: "List recent git commits (newest first) for a coding workspace, optionally limited to a path subset.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "max_count": {"type": "integer"}
                },
                "required": ["workspace_root"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: Surfaces::GUI,
        }
        }),
        entry(|| {
            ToolDef {
            name: "coding_git_show",
            description: "Show a single git commit's metadata, per-file stats, and capped diff for a coding workspace.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "commit": {"type": "string"},
                    "max_bytes": {"type": "integer"}
                },
                "required": ["workspace_root", "commit"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: Surfaces::GUI,
        }
        }),
        entry(|| {
            ToolDef {
            name: "coding_run_checks",
            description: "Run a curated project check (build/test/lint/typecheck) from a fixed allowlist inside a coding workspace and capture structured pass/fail output. Use coding_git_diff to review changes first. Known checks: cargo-check, cargo-build, cargo-test, cargo-clippy, cargo-fmt-check, tsc, vitest, eslint, npm-build. Only cargo-test and vitest accept an optional filter.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "check": {
                        "type": "string",
                        "enum": check_enum.clone()
                    },
                    "filter": {"type": "string"},
                    "timeout_secs": {"type": "integer"}
                },
                "required": ["workspace_root", "check"],
            }),
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI,
        }
        }),
        entry(|| {
            ToolDef {
            name: "coding_verify",
            description: "Run an ordered list of curated checks in one pass, stopping at the first failure unless continue_on_failure is set, and return per-check results plus an overall pass/fail. Use after applying patches and before committing. Each check is from the same allowlist as coding_run_checks.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "checks": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": check_enum.clone()
                        }
                    },
                    "continue_on_failure": {"type": "boolean"},
                    "timeout_secs": {"type": "integer"}
                },
                "required": ["workspace_root", "checks"],
            }),
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI,
        }
        }),
        entry(|| {
            ToolDef {
            name: "coding_diagnostics",
            description: "Run a compiler/typechecker/linter pass (cargo check, tsc, or eslint) in a coding workspace and return structured diagnostics: a flat list of {file, line, column, severity, code, message} plus error/warning counts. Use to inspect build/type/lint errors without producing binaries. Note: this executes the project's own build/config code (cargo runs build.rs and proc-macros; tsc/eslint run the project's JS config), so it is treated as a mutating, approval-gated action. Sources: cargo (cargo check --message-format=json), tsc (tsc --noEmit), eslint (eslint -f json).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "source": {
                        "type": "string",
                        "enum": diagnostics_enum.clone()
                    },
                    "timeout_secs": {"type": "integer"}
                },
                "required": ["workspace_root", "source"],
            }),
            // Executes workspace-controlled code (build.rs / proc-macros / JS lint+tsc config),
            // so it is Medium (mutating-class), matching coding_run_checks, not ReadOnly.
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI,
        }
        }),
        entry(|| {
            ToolDef {
            name: "coding_search",
            description: "Search the coding workspace with ripgrep and return structured matches: a flat list of {file, line, column, line_text, submatches} (file paths are workspace-relative). Respects .gitignore and skips hidden files. Use to locate symbols, identifiers, or strings before editing. The pattern is a regex by default; set fixed_strings=true for a literal search. Optionally restrict to a path subset and/or file globs.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "workspace_root": {"type": "string"},
                    "pattern": {"type": "string"},
                    "path": {"type": "string"},
                    "globs": {"type": "array", "items": {"type": "string"}},
                    "case_insensitive": {"type": "boolean"},
                    "fixed_strings": {"type": "boolean"},
                    "max_results": {"type": "integer"},
                    "timeout_secs": {"type": "integer"}
                },
                "required": ["workspace_root", "pattern"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: Surfaces::GUI,
        }
        }),
        // ─── Area B: system_* (clipboard/shell/archive) (T3 Gate 2) ──────────
        entry(|| ToolDef {
            name: "clipboard_read",
            description: "Read text from the system clipboard.",
            input_schema: json!({
                "type": "object",
                "properties": {},
            }),
            danger: DangerLevel::Safe,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "clipboard_write",
            description: "Write text to the system clipboard.",
            input_schema: json!({
                "type": "object",
                "properties": { "content": {"type": "string"} },
                "required": ["content"],
            }),
            danger: DangerLevel::Safe,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "shell_execute",
            description: "Execute a shell command and capture output (stderr/stdout merged).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "working_dir": {"type": "string"},
                    "timeout_secs": {"type": "integer"},
                },
                "required": ["command"],
            }),
            danger: DangerLevel::High,
            surfaces: local_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "archive_compress",
            description: "Compress files into ZIP, 7z or TAR. Sensitive-path rules apply to every descendant; forbidden or unreadable sources abort the operation without replacing an existing archive.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "output_path": {"type": "string"},
                    "format": {"type": "string"},
                    "password": {"type": "string"},
                    "compression_level": {"type": "integer"},
                },
                "required": ["paths", "output_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "archive_decompress",
            description: "Extract an archive file to a local directory.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "archive_path": {"type": "string"},
                    "output_dir": {"type": "string"},
                    "password": {"type": "string"},
                    "create_subfolder": {"type": "boolean"},
                },
                "required": ["archive_path", "output_dir"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        // ─── Area C: remote_* + aeroftp_* aliases (T3 Gate 2) ────────────────
        entry(|| {
            ToolDef {
            name: "aeroftp_list_servers",
            description:
                "List saved server profiles from the encrypted vault. Passwords are never exposed. Returns lean identity fields by default; pass include_capabilities:true to embed the per-profile transfer_capabilities block.",
            input_schema: list_servers_schema(),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        // The aliases take the same arguments: with an empty schema a model
        // never learns it can filter or page, and on a large vault it only
        // sees the first page of the list.
        entry(|| ToolDef {
            name: "remote_list_servers",
            description: "Alias of aeroftp_list_servers.",
            input_schema: list_servers_schema(),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "server_list_saved",
            description: "Alias of aeroftp_list_servers (legacy GUI/CLI name).",
            input_schema: list_servers_schema(),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_list_files",
            description: "List one level of a remote directory (non-recursive). Supports pagination (limit/offset), sort (name|size|mtime), reverse, files_only/dirs_only filters, and size/mtime range filters. Default limit: 200, hard cap: 5000. For a recursive listing use aeroftp_tree, which emits the same entry shape plus a `depth` field; do not issue N sequential calls here to walk a subtree.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "limit": {"type": "integer", "description": "Max entries to return after filtering/sorting (default 200, cap 5000)"},
                    "offset": {"type": "integer", "description": "Skip first N entries after filtering/sorting (default 0)"},
                    "sort": {"type": "string", "enum": ["name", "size", "mtime"], "description": "Sort key (default: name)"},
                    "reverse": {"type": "boolean", "description": "Reverse sort order (default: false)"},
                    "files_only": {"type": "boolean", "description": "Drop directories from results (default: false)"},
                    "dirs_only": {"type": "boolean", "description": "Drop files from results (default: false)"},
                    "min_size": {"type": "integer", "description": "Keep only files with size >= min_size bytes (directories are always retained when not filtered out by dirs/files_only)"},
                    "max_size": {"type": "integer", "description": "Keep only files with size <= max_size bytes"},
                    "min_mtime": {"type": "string", "description": "Keep only entries with modified >= this ISO 8601 timestamp (e.g. '2026-04-01T00:00:00Z'). Entries without mtime are preserved."},
                    "max_mtime": {"type": "string", "description": "Keep only entries with modified <= this ISO 8601 timestamp."},
                },
                "required": ["server"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_list",
            description: "Legacy alias of aeroftp_list_files.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "limit": {"type": "integer"},
                    "offset": {"type": "integer"},
                    "sort": {"type": "string", "enum": ["name", "size", "mtime"]},
                    "reverse": {"type": "boolean"},
                    "files_only": {"type": "boolean"},
                    "dirs_only": {"type": "boolean"},
                    "min_size": {"type": "integer"},
                    "max_size": {"type": "integer"},
                    "min_mtime": {"type": "string"},
                    "max_mtime": {"type": "string"},
                },
                "required": ["server"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_list_files",
            description: "Alias of aeroftp_list_files.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "limit": {"type": "integer"},
                    "offset": {"type": "integer"},
                    "sort": {"type": "string", "enum": ["name", "size", "mtime"]},
                    "reverse": {"type": "boolean"},
                    "files_only": {"type": "boolean"},
                    "dirs_only": {"type": "boolean"},
                    "min_size": {"type": "integer"},
                    "max_size": {"type": "integer"},
                    "min_mtime": {"type": "string"},
                    "max_mtime": {"type": "string"},
                },
                "required": ["server"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "aeroftp_read_file",
            description: "Read a remote text file preview.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "preview_kb": {"type": "integer"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_read",
            description: "Legacy alias of aeroftp_read_file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "preview_kb": {"type": "integer"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_read_file",
            description: "Alias of aeroftp_read_file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "preview_kb": {"type": "integer"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "aeroftp_file_info",
            description: "Get metadata for a remote file or directory.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_info",
            description: "Legacy alias of aeroftp_file_info.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_file_info",
            description: "Alias of aeroftp_file_info.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_stat",
            description: "Alias of aeroftp_file_info.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_search_files",
            description: "Search for files matching a glob pattern on a remote server. Supports pagination (limit/offset), sort (name|size|mtime), reverse, files_only/dirs_only filters, and size/mtime range filters. Default limit: 100, hard cap: 5000.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "pattern": {"type": "string"},
                    "limit": {"type": "integer", "description": "Max results to return after filtering/sorting (default 100, cap 5000)"},
                    "offset": {"type": "integer", "description": "Skip first N results after filtering/sorting (default 0)"},
                    "sort": {"type": "string", "enum": ["name", "size", "mtime"], "description": "Sort key (default: name)"},
                    "reverse": {"type": "boolean", "description": "Reverse sort order (default: false)"},
                    "files_only": {"type": "boolean", "description": "Drop directories from results (default: false)"},
                    "dirs_only": {"type": "boolean", "description": "Drop files from results (default: false)"},
                    "min_size": {"type": "integer", "description": "Keep only files with size >= min_size bytes"},
                    "max_size": {"type": "integer", "description": "Keep only files with size <= max_size bytes"},
                    "min_mtime": {"type": "string", "description": "Keep only entries with modified >= this ISO 8601 timestamp"},
                    "max_mtime": {"type": "string", "description": "Keep only entries with modified <= this ISO 8601 timestamp"},
                },
                "required": ["server", "pattern"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_search",
            description: "Legacy alias of aeroftp_search_files.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "pattern": {"type": "string"},
                    "limit": {"type": "integer"},
                    "offset": {"type": "integer"},
                    "sort": {"type": "string", "enum": ["name", "size", "mtime"]},
                    "reverse": {"type": "boolean"},
                    "files_only": {"type": "boolean"},
                    "dirs_only": {"type": "boolean"},
                    "min_size": {"type": "integer"},
                    "max_size": {"type": "integer"},
                    "min_mtime": {"type": "string"},
                    "max_mtime": {"type": "string"},
                },
                "required": ["server", "pattern"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_search_files",
            description: "Alias of aeroftp_search_files.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "pattern": {"type": "string"},
                    "limit": {"type": "integer"},
                    "offset": {"type": "integer"},
                    "sort": {"type": "string", "enum": ["name", "size", "mtime"]},
                    "reverse": {"type": "boolean"},
                    "files_only": {"type": "boolean"},
                    "dirs_only": {"type": "boolean"},
                    "min_size": {"type": "integer"},
                    "max_size": {"type": "integer"},
                    "min_mtime": {"type": "string"},
                    "max_mtime": {"type": "string"},
                },
                "required": ["server", "pattern"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "aeroftp_upload_file",
            description: "Upload a local file or inline text content to a remote server.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "remote_path": {"type": "string"},
                    "local_path": {"type": "string"},
                    "content": {"type": "string"},
                    "create_parents": {"type": "boolean"},
                    "no_clobber": {"type": "boolean"},
                },
                "required": ["server", "remote_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_upload",
            description: "Legacy alias of aeroftp_upload_file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "remote_path": {"type": "string"},
                    "local_path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["server", "remote_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_upload_file",
            description: "Alias of aeroftp_upload_file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "remote_path": {"type": "string"},
                    "local_path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["server", "remote_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "aeroftp_upload_many",
            description: "Upload multiple local files to a remote server.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "items": {"type": "array"},
                    "continue_on_error": {"type": "boolean"},
                },
                "required": ["server", "items"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_upload_many",
            description: "Alias of aeroftp_upload_many.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "items": {"type": "array"},
                    "continue_on_error": {"type": "boolean"},
                },
                "required": ["server", "items"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "aeroftp_download_file",
            description: "Download a remote file to a local path.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "remote_path": {"type": "string"},
                    "local_path": {"type": "string"},
                },
                "required": ["server", "remote_path", "local_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_download",
            description: "Legacy alias of aeroftp_download_file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "remote_path": {"type": "string"},
                    "local_path": {"type": "string"},
                },
                "required": ["server", "remote_path", "local_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_download_file",
            description: "Alias of aeroftp_download_file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "remote_path": {"type": "string"},
                    "local_path": {"type": "string"},
                },
                "required": ["server", "remote_path", "local_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "aeroftp_create_directory",
            description: "Create a directory on a remote server.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_mkdir",
            description: "Legacy alias of aeroftp_create_directory.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_create_directory",
            description: "Alias of aeroftp_create_directory.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_delete",
            description: "Delete one or more remote entries. Deleting a directory requires `recursive=true`; without it a non-empty directory is refused. With `dry_run=true` nothing is deleted and every entry reports `would_delete: true` plus the bytes that would be reclaimed, so a dry-run can be diffed against the real run.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "recursive": {"type": "boolean", "description": "Required to delete a directory and everything under it (default: false)"},
                    "dry_run": {"type": "boolean", "description": "Preview only: delete nothing, report what would go (default: false)"},
                    "continue_on_error": {"type": "boolean"},
                },
                "required": ["server"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_delete_many",
            description: "Alias of aeroftp_delete_many.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "recursive": {"type": "boolean", "description": "Required to delete a directory and everything under it (default: false)"},
                    "dry_run": {"type": "boolean", "description": "Preview only: delete nothing, report what would go (default: false)"},
                    "continue_on_error": {"type": "boolean"},
                },
                "required": ["server", "paths"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_delete",
            description: "Legacy alias of aeroftp_delete.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "recursive": {"type": "boolean", "description": "Required to delete a directory and everything under it (default: false)"},
                    "dry_run": {"type": "boolean", "description": "Preview only: delete nothing, report what would go (default: false)"},
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_delete_many",
            description: "Batch delete remote entries. Deleting a directory requires `recursive=true`; without it a non-empty directory is refused. With `dry_run=true` nothing is deleted: every result carries `deleted: false` and `would_delete: true` plus `bytes`, in the same results/summary envelope the real run returns, so the two can be diffed.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "recursive": {"type": "boolean", "description": "Required to delete a directory and everything under it (default: false)"},
                    "dry_run": {"type": "boolean", "description": "Preview only: delete nothing, report what would go (default: false)"},
                    "continue_on_error": {"type": "boolean"},
                },
                "required": ["server", "paths"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "aeroftp_rename",
            description: "Rename or move a file/directory on a remote server.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "from": {"type": "string"},
                    "to": {"type": "string"},
                },
                "required": ["server", "from", "to"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "remote_rename",
            description: "Legacy alias of aeroftp_rename.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "from": {"type": "string"},
                    "to": {"type": "string"},
                },
                "required": ["server", "from", "to"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_edit",
            description: "Find-and-replace on a remote UTF-8 text file without downloading it locally. Replaces all occurrences by default, or only the first when `first=true`. Returns the number of replacements and bytes before/after. If no match is found, the file is NOT re-uploaded (no-op). Rejects binary files, files larger than 10 MB, and directories. On a server that cannot replace a file in one step the edit is refused and nothing is written. Where that server's replace sets the previous file aside (MEGA through the native API, Filen, FileLu, Dropbox, Koofr, Drime, kDrive, Dosya, WebDAV), `allow_non_atomic` true accepts it: the previous file is set aside, the new one is moved into its place, and the old one is then deleted.",
            input_schema: json!({ "type": "object", "properties": {
                "server": { "type": "string", "description": "Server name or ID" },
                "path": { "type": "string", "description": "Remote file path (UTF-8 text)" },
                "find": { "type": "string", "description": "Literal string to search for (not a regex)" },
                "replace": { "type": "string", "description": "Replacement string" },
                "first": { "type": "boolean", "description": "Replace only the first occurrence (default: false: replace all)" },
                "allow_non_atomic": { "type": "boolean", "description": "Only for a server whose replace sets the previous file aside (MEGA through the native API, Filen, FileLu, Dropbox, Koofr, Drime, kDrive, Dosya, WebDAV): when true, the previous file is set aside, the new one is moved into its place, and the old one is then deleted, with a short moment with no file. Default: false, which refuses the edit there and writes nothing. Any other server that cannot replace a file in one step refuses the edit either way." }
            }, "required": ["server", "path", "find", "replace"] }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_edit",
            description:
                "Legacy alias of aeroftp_edit (GUI surface uses a different implementation).",
            input_schema: json!({ "type": "object", "properties": {
                "server": { "type": "string" },
                "path": { "type": "string" },
                "find": { "type": "string" },
                "replace": { "type": "string" },
                "first": { "type": "boolean" },
                "allow_non_atomic": { "type": "boolean", "description": "Only for a server whose replace sets the previous file aside (MEGA through the native API, Filen, FileLu, Dropbox, Koofr, Drime, kDrive, Dosya, WebDAV): when true, the previous file is set aside, the new one is moved into its place, and the old one is then deleted, with a short moment with no file. Default: false, which refuses the edit there and writes nothing. Any other server that cannot replace a file in one step refuses the edit either way." }
            }, "required": ["server", "path", "find", "replace"] }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "remote_versions",
            description: "Browse and manage a remote file's version history (S3-family and other version-aware providers). action=list returns versions newest-first ({version_id, modified, size, modified_by}); action=restore copies an older version forward to a new current version (needs version_id); action=purge permanently deletes one version (needs version_id, irreversible). Defaults to list.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string", "description": "Remote file path"},
                    "action": {"type": "string", "enum": ["list", "restore", "purge"], "description": "Default: list"},
                    "version_id": {"type": "string", "description": "Required for restore and purge (from action=list)"},
                },
                "required": ["path"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| {
            ToolDef {
            name: "remote_trash",
            description: "Browse and manage the S3-family soft-delete trash under a prefix (every version and delete marker from ListObjectVersions). action=list returns entries ({key, display_key, version_id, is_delete_marker, is_latest, size, last_modified}); set include_noncurrent=true to also list older versions. action=undelete drops a delete marker so the object reappears (needs key+version_id); action=restore copies an older version forward (needs key+version_id); action=purge permanently removes one version or marker (needs key+version_id); action=empty purges the whole trash under the prefix (defaults to dry_run=true, a preview that deletes nothing; a real whole-bucket purge with an empty prefix also needs confirm_whole_bucket=true). All destructive actions are irreversible. S3 only. Defaults to list.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "prefix": {"type": "string", "description": "Key prefix to scope the trash (default: whole bucket)"},
                    "action": {"type": "string", "enum": ["list", "undelete", "restore", "purge", "empty"], "description": "Default: list"},
                    "key": {"type": "string", "description": "Raw object key from action=list; required for undelete, restore, purge"},
                    "version_id": {"type": "string", "description": "Required for undelete, restore, purge"},
                    "include_noncurrent": {"type": "boolean", "description": "List older (non-current) versions too. Default false."},
                    "dry_run": {"type": "boolean", "description": "For action=empty: preview only, delete nothing. Default true."},
                    "confirm_whole_bucket": {"type": "boolean", "description": "For action=empty with dry_run=false and an empty prefix: explicit acknowledgement of a whole-bucket purge. Default false."},
                },
                "required": [],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_storage_quota",
            description: "Get storage usage and quota for a remote server. By default returns the provider's reported quota (fast, one API call). For backends with no quota API (raw FTP/FTPS, most S3/WebDAV) set scan:true to recursively sum file sizes and get a real used figure (mirrors CLI `df --scan`); combined with a provider total it yields used/total/used_percent. total_bytes is null when the limit was not determined (the service sends none, or its quota could not be read), and with it free_bytes in the default answer or used_percent in a scan: null is neither proof of unlimited space nor a full disk. The scan is bounded (depth 100, 500k entries; scan_truncated:true when a cap is hit) and never runs unless you opt in. Use full:true to scan from the account root, or path to scan a specific subtree (default '/').",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "scan": {"type": "boolean", "description": "Recursively scan the tree to compute used bytes. Default false (use the provider quota API)."},
                    "full": {"type": "boolean", "description": "With scan:true, scan from the account root '/' instead of the path argument."},
                    "path": {"type": "string", "description": "With scan:true and full unset, the subtree root to scan. Default '/'."}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| {
            ToolDef {
            name: "remote_storage_quota",
            description:
                "Alias of aeroftp_storage_quota (supports the same scan/full/path arguments). A null total_bytes, and the free_bytes or used_percent beside it, means that the limit was not determined.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "scan": {"type": "boolean", "description": "Recursively scan the tree to compute used bytes. Default false."},
                    "full": {"type": "boolean", "description": "With scan:true, scan from the account root '/'."},
                    "path": {"type": "string", "description": "With scan:true and full unset, the subtree root to scan. Default '/'."}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_hashsum",
            description: "Compute a cryptographic hash of a remote file by downloading it and hashing the bytes locally. Always transfers the file; does not use a server-side digest even when the backend has one. Hard cap: 256 MB per file (returns `error: file_too_large` above the cap). Algorithms: sha256 (default), sha1, sha512, md5, blake3.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "path": {"type": "string", "description": "Remote file path"},
                    "algorithm": {
                        "type": "string",
                        "enum": ["sha256", "sha1", "sha512", "md5", "blake3"],
                        "description": "Hash algorithm (default: sha256)"
                    }
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_hashsum",
            description: "Alias of aeroftp_hashsum.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "algorithm": {"type": "string", "enum": ["sha256", "sha1", "sha512", "md5", "blake3"]}
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_head",
            description: "Return the first N lines of a remote UTF-8 text file (default 50, cap 10000). Mirrors `aeroftp head` from the CLI. Streams the file through `download_to_bytes` then splits on newlines, so non-UTF-8 bytes are replaced with U+FFFD. Hard cap on file size: 16 MB. Use aeroftp_download_file + local processing for larger files.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "path": {"type": "string", "description": "Remote file path"},
                    "lines": {"type": "integer", "description": "Number of lines to return (default 50, cap 10000)"}
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_head",
            description: "Alias of aeroftp_head.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "lines": {"type": "integer"}
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_tail",
            description: "Return the last N lines of a remote UTF-8 text file (default 50, cap 10000). Mirrors `aeroftp tail` from the CLI. Useful for log inspection without downloading the full file. Streams the file through `download_to_bytes`. Hard cap on file size: 16 MB. Note: this is NOT a streaming `tail -f`: it is a one-shot read. For continuous follow, use the local CLI on a downloaded copy.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "path": {"type": "string", "description": "Remote file path"},
                    "lines": {"type": "integer", "description": "Number of lines to return (default 50, cap 10000)"}
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_tail",
            description: "Alias of aeroftp_tail.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "lines": {"type": "integer"}
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_tree",
            description: "Recursively list the contents of a remote directory as a flat JSON array, bounded by max_depth and max_entries. Mirrors `aeroftp tree` from the CLI. Output is flat (each entry includes `path` and `depth`) rather than nested: agents reconstruct hierarchy from `path` if needed, which is cheaper than deep nested JSON on large trees. Defaults: max_depth=3, max_entries=500. Hard caps: max_depth=20, max_entries=5000. Use this instead of N sequential aeroftp_list_files calls when exploring a layout.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "path": {"type": "string", "description": "Root directory to walk (default: '/')"},
                    "max_depth": {"type": "integer", "description": "Max recursion depth (default 3, cap 20). depth=0 is the root listing only."},
                    "max_entries": {"type": "integer", "description": "Stop after collecting this many entries (default 500, cap 5000). When reached, response sets truncated=true."},
                    "files_only": {"type": "boolean", "description": "Drop directories from the output (descent still happens)"},
                    "dirs_only": {"type": "boolean", "description": "Drop files from the output (still walks dir contents)"}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_tree",
            description: "Alias of aeroftp_tree.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "max_depth": {"type": "integer"},
                    "max_entries": {"type": "integer"},
                    "files_only": {"type": "boolean"},
                    "dirs_only": {"type": "boolean"}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_transfer",
            description: "Cross-profile single-file transfer between two saved server profiles. Streams source -> temp -> dest without exposing local paths to the agent. Refuses identical src/dst profiles. Mirrors `cross_profile_transfer` in the GUI; uses delta upload when the destination is SFTP key-based with rsync helper.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "src_server": {"type": "string", "description": "Source server name or ID (fuzzy match accepted)"},
                    "src_path": {"type": "string", "description": "Remote file path on the source profile"},
                    "dst_server": {"type": "string", "description": "Destination server name or ID"},
                    "dst_path": {"type": "string", "description": "Remote file path on the destination profile"},
                    "skip_existing": {"type": "boolean", "description": "Skip equal-size files when destination time is not older; use size only for missing or incomparable times (default: false)"},
                    "dry_run": {"type": "boolean", "description": "Plan without transferring (default: false)"}
                },
                "required": ["src_server", "src_path", "dst_server", "dst_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_transfer",
            description: "Alias of aeroftp_transfer.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "src_server": {"type": "string"},
                    "src_path": {"type": "string"},
                    "dst_server": {"type": "string"},
                    "dst_path": {"type": "string"},
                    "skip_existing": {"type": "boolean"},
                    "dry_run": {"type": "boolean"}
                },
                "required": ["src_server", "src_path", "dst_server", "dst_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_transfer_tree",
            description: "Cross-profile recursive directory transfer between two saved server profiles. Plans the full file set first, then copies one file at a time reusing the same source/destination connection across the whole batch. Default cap: 1000 files per call, hard cap 10000. With `dry_run=true` returns the planned file list (or summary if `summary_only=true`).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "src_server": {"type": "string", "description": "Source server name or ID"},
                    "src_path": {"type": "string", "description": "Remote source directory"},
                    "dst_server": {"type": "string", "description": "Destination server name or ID"},
                    "dst_path": {"type": "string", "description": "Remote destination directory"},
                    "skip_existing": {"type": "boolean", "description": "Skip equal-size files when destination time is not older; use size only for missing or incomparable times (default: false)"},
                    "dry_run": {"type": "boolean", "description": "Plan without transferring (default: false)"},
                    "max_files": {"type": "integer", "description": "Soft cap on planned files (default 1000, hard cap 10000). Plans exceeding the cap are rejected: narrow the path first."},
                    "summary_only": {"type": "boolean", "description": "When dry_run=true, return only counters instead of the per-file plan (default: false)"}
                },
                "required": ["src_server", "src_path", "dst_server", "dst_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_transfer_tree",
            description: "Alias of aeroftp_transfer_tree.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "src_server": {"type": "string"},
                    "src_path": {"type": "string"},
                    "dst_server": {"type": "string"},
                    "dst_path": {"type": "string"},
                    "skip_existing": {"type": "boolean"},
                    "dry_run": {"type": "boolean"},
                    "max_files": {"type": "integer"},
                    "summary_only": {"type": "boolean"}
                },
                "required": ["src_server", "src_path", "dst_server", "dst_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_touch",
            description: "Create an empty file or report an existing one. If the path exists, the call is a no-op (`action=\"exists\"`); otherwise an empty zero-byte file is uploaded (`action=\"created\"`). Useful for cache-bust triggers, lock files, `.maintenance` markers, opcache reset markers. Mtime-bump on existing files is NOT supported (most providers lack a portable utime API): `touch` on existing files reports the state without modifying it.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "path": {"type": "string", "description": "Remote file path to touch"}
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_touch",
            description: "Alias of aeroftp_touch.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"}
                },
                "required": ["server", "path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_cleanup",
            description: "Find and optionally remove orphan `.aerotmp` files left by interrupted uploads (proftpd / sftp atomic-write pattern). With `dry_run=true` (default) returns the list of orphan paths and total bytes; with `dry_run=false` deletes them and reports `cleaned`/`bytes_freed`. Hard cap: 100k entries scanned. On Backblaze B2 it also lists, and with dry_run false cancels, unfinished large-file uploads at least min_age_hours old. Mirrors `aeroftp cleanup` from the CLI.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "path": {"type": "string", "description": "Remote root directory to scan (default: '/')"},
                    "dry_run": {"type": "boolean", "description": "List orphans without deleting (default: true)"},
                    "min_age_hours": {"type": "number", "description": "Minimum age in hours of an unfinished large-file upload before cleanup may cancel it (default: 24). Uploads with an unknown start time are reported but never cancelled."}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_cleanup",
            description: "Alias of aeroftp_cleanup.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "dry_run": {"type": "boolean"},
                    "min_age_hours": {"type": "number"}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_speed",
            description: "Throughput benchmark for a saved profile: uploads a random payload, downloads it back, optionally verifies SHA-256 integrity, then deletes the test artifact. Returns upload/download bps + Mbps, integrity_verified, cleanup_ok. Default size 4 MiB, max 64 MiB (MCP cap), iterations clamped 1..3 (vs CLI 1..10): agent-grade fast probe rather than long benchmark. Mirrors `aeroftp speed` from the CLI but tighter caps.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "size_mb": {"type": "integer", "description": "Test payload size in MiB (default 4, cap 64)"},
                    "iterations": {"type": "integer", "description": "Number of upload/download cycles (default 1, cap 3)"},
                    "verify_integrity": {"type": "boolean", "description": "Compare SHA-256 of upload vs download (default: true)"},
                    "remote_path": {"type": "string", "description": "Optional explicit remote test path (default: '/.aeroftp-speedtest-<uuid>.dat'). Caller is responsible for choosing a writable location. The path must not already exist: an existing file is refused, never overwritten."}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_speed",
            description: "Alias of aeroftp_speed.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "size_mb": {"type": "integer"},
                    "iterations": {"type": "integer"},
                    "verify_integrity": {"type": "boolean"},
                    "remote_path": {"type": "string"}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::Medium,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_sync_doctor",
            description: "Preflight risk summary for a sync between a local directory and a remote one. Lighter than `aeroftp_sync_tree dry_run=true`: counts files+bytes on both sides and emits a list of human-readable risk strings (delete enabled, bidirectional with no track-renames, remote unreachable, ...) plus a `suggested_next_command` agent can echo to the user. NO file-level plan. Hard cap on remote scan: 500k entries / depth 100. Mirrors `aeroftp sync-doctor` from the CLI.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "local_dir": {"type": "string", "description": "Local directory to compare"},
                    "remote_dir": {"type": "string", "description": "Remote directory to compare"},
                    "direction": {"type": "string", "enum": ["upload", "download", "both"], "description": "Planned sync direction (default: 'both')"},
                    "delete": {"type": "boolean", "description": "Whether the planned sync would delete orphans (raises a risk string)"},
                    "track_renames": {"type": "boolean", "description": "Whether the planned sync would track renames (default: false)"},
                    "checksum": {"type": "boolean", "description": "Whether the planned sync would request checksums (default: false)"},
                    "exclude": {"type": "array", "items": {"type": "string"}, "description": "Glob patterns to exclude during scan"}
                },
                "required": ["server", "local_dir", "remote_dir"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_sync_doctor",
            description: "Alias of aeroftp_sync_doctor.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "local_dir": {"type": "string"},
                    "remote_dir": {"type": "string"},
                    "direction": {"type": "string", "enum": ["upload", "download", "both"]},
                    "delete": {"type": "boolean"},
                    "track_renames": {"type": "boolean"},
                    "checksum": {"type": "boolean"},
                    "exclude": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["server", "local_dir", "remote_dir"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_dedupe",
            description: "Detect duplicates on remote. similarity='exact' (default): fast path SHA-256 after size prefilter (unchanged behavior). similarity='non-identical': stage capped downloads (preserve ext for modality) then shared engine (pHash/SimHash/TLSH). Supports distance. Same modes + dry_run + caps. Returns similarity in response, and `skipped`: files not compared for their size.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "path": {"type": "string", "description": "Remote root to scan (default: '/')"},
                    "mode": {"type": "string", "enum": ["newest", "oldest", "largest", "smallest", "list"], "description": "How to choose the keeper of each duplicate group (default: 'list')"},
                    "dry_run": {"type": "boolean", "description": "Skip deletion even when mode != list (default: true)"},
                    "similarity": {"type": "string", "enum": ["exact", "non-identical"], "description": "exact (default, fast SHA-256) or non-identical (engine)"},
                    "distance": {"type": "integer", "description": "Distance threshold for non-identical (TLSH default 100)"}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| {
            ToolDef {
            name: "remote_dedupe",
            description: "Alias of aeroftp_dedupe (supports similarity + distance for Phase 3 non-identical).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "path": {"type": "string"},
                    "mode": {"type": "string", "enum": ["newest", "oldest", "largest", "smallest", "list"]},
                    "dry_run": {"type": "boolean"},
                    "similarity": {"type": "string", "enum": ["exact", "non-identical"]},
                    "distance": {"type": "integer"}
                },
                "required": ["server"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_reconcile",
            description: "Categorized local/remote diff with match, differ, missing_local, missing_remote and checksum_failed buckets, elapsed time and suggested_next_command. Size comparison by default. With checksum=true, eligible equal-size pairs compare BLAKE3 of local bytes and a capped remote download; oversized pairs retain an explicitly flagged size verdict and checksum failures are unverified/partial. In contrast, aeroftp_check_tree uses comparable SHA-256 where available and otherwise falls back to size, so the two tools can report different verdicts for equal-size content changes. Full lists are returned without max_entries_reported caps; summary_only drops the group arrays.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Server name or ID"},
                    "local_dir": {"type": "string", "description": "Local directory"},
                    "remote_dir": {"type": "string", "description": "Remote directory"},
                    "checksum": {"type": "boolean", "description": "Hash both sides of each equal-size pair with blake3 (default: false). The remote side is read through a capped download (256 MB per file, the hashsum ceiling): provider-independent, but the cost is the download. Larger files keep their size verdict, flagged on the entry and counted in the summary. Failed checksum attempts go into groups.checksum_failed, never match or differ; summary.checksum_errors and checksum_failed_count count them, and status is partial even in summary_only mode."},
                    "one_way": {"type": "boolean", "description": "Skip remote-only entries (default: false)"},
                    "exclude": {"type": "array", "items": {"type": "string"}, "description": "Glob patterns to exclude"},
                    "summary_only": {"type": "boolean", "description": "Drop the `groups` arrays: only counters + elapsed + suggested_next_command (default: false)"}
                },
                "required": ["server", "local_dir", "remote_dir"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "remote_reconcile",
            description: "Alias of aeroftp_reconcile.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "local_dir": {"type": "string"},
                    "remote_dir": {"type": "string"},
                    "checksum": {"type": "boolean"},
                    "one_way": {"type": "boolean"},
                    "exclude": {"type": "array", "items": {"type": "string"}},
                    "summary_only": {"type": "boolean"}
                },
                "required": ["server", "local_dir", "remote_dir"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_agent_connect",
            description: "Single-shot agent connect surface. Returns one JSON payload with per-block status (`connect`, `capabilities`, `quota`, `path`) so the agent can decide go/no-go and gracefully degrade. Replaces the boilerplate sequence of `connect → about → df → ls /`. `connect.status` is the critical signal; `unsupported`/`unavailable`/`error` on other blocks are non-fatal.",
            input_schema: json!({
                "type": "object",
                "properties": { "server": {"type": "string", "description": "Server name or ID (exact match preferred; unique substring also accepted)"} },
                "required": ["server"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }
        }),
        entry(|| ToolDef {
            name: "agent_connect",
            description: "Alias of aeroftp_agent_connect.",
            input_schema: json!({
                "type": "object",
                "properties": { "server": {"type": "string"} },
                "required": ["server"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: remote_surfaces,
        }),
        entry(|| ToolDef {
            name: "server_exec",
            description: "Execute a vault-backed server operation without exposing credentials.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "operation": {"type": "string", "enum": ["ls", "cat", "stat", "find", "df"]},
                    "path": {"type": "string"},
                    "pattern": {"type": "string"},
                },
                "required": ["server", "operation"],
            }),
            danger: DangerLevel::High,
            surfaces: remote_surfaces,
        }),
        // ─── Area D: rag_*, agent_memory_* (T3 Gate 2) ──────────────
        entry(|| ToolDef {
            name: "rag_index",
            description: "Index a local directory for retrieval (file list with optional preview).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "recursive": {"type": "boolean"},
                    "max_files": {"type": "integer"},
                },
                "required": ["path"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "rag_search",
            description: "Full-text search inside a local directory (case-insensitive substring).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "path": {"type": "string"},
                    "max_results": {"type": "integer"},
                },
                "required": ["query"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "agent_memory_write",
            description: "Persist a categorized memory note for a project (SQLite-backed).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "entry": {"type": "string"},
                    "category": {"type": "string"},
                    "project_path": {"type": "string"},
                },
                "required": ["entry", "project_path"],
            }),
            danger: DangerLevel::Medium,
            surfaces: local_surfaces,
        }),
        entry(|| {
            ToolDef {
            name: "gui_state",
            description: "Inspect the running GUI with a redacted snapshot. Use only when the user asks to watch work in the app. No credentials or file contents.",
            input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            danger: DangerLevel::ReadOnly,
            surfaces: Surfaces::GUI,
        }
        }),
        entry(|| ToolDef {
            name: "gui_wait",
            description: "Wait for a bounded condition in the running GUI. No headless fallback.",
            input_schema: json!({ "type": "object", "properties": {
                "condition": { "type": "string", "enum": ["connected", "disconnected", "idle", "unlocked"] },
                "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 30000 }
            }, "required": ["condition"], "additionalProperties": false }),
            danger: DangerLevel::ReadOnly,
            surfaces: Surfaces::GUI,
        }),
        entry(|| {
            ToolDef {
            name: "gui_run",
            description: "Run a visible GUI navigation, selection, refresh, view, disconnect, Stop or bounded Settings action. AeroTools actions open/read/close workspace metadata or ensure editor/terminal/agent visibility without hiding existing panels. They never create terminal tabs, start shells, send chat or read/save editor contents. Security Tools blocks workspace changes. Human input interrupts control. Saved profiles connect by exact profile_id with vault credentials kept internal. Settings actions cover only the owned safe surface: open/read/update/close for allowlisted general preferences and AI provider/model enabled flags, per-provider default model and bounded generation parameters. No click, script, unlock, credential or API-key read/write, or file-write action is supported. Optional speed_percent (10-400) is allowed only on the first mutating dispatch of this session and ONLY if the user explicitly asked. Omit it otherwise. Human badge controls own later speed changes and Pause/Resume; agents cannot change those controls or Settings defaults/presets. A paused reply means no dispatch: obtain a fresh request after human Resume, never replay an in-flight action.",
            input_schema: json!({ "type": "object", "properties": {
                "intent": { "type": "string", "enum": ["show_view", "navigate", "refresh", "select", "connect", "disconnect", "stop", "settings_open", "settings_read", "settings_update", "settings_close", "tools_open", "tools_read", "tools_close", "aerosync_open", "aerosync_compare", "aerosync_close"] },
                "profile_id": { "type": "string", "pattern": "^[A-Za-z0-9_-]{1,256}$", "maxLength": 256 },
                "panel": { "type": "string", "enum": ["remote", "local", "local2"] },
                "view": { "type": "string", "enum": ["servers", "files"] },
                "path": { "type": "string", "maxLength": 4096 },
                "names": { "type": "array", "items": { "type": "string" }, "maxItems": 100 },
                "mode": { "type": "string", "enum": ["names", "all", "none"] },
                "tool": { "type": "string", "enum": ["editor", "terminal", "agent"], "description": "Optional tools_open panel to ensure visible without hiding other panels; blocked if responsive capacity is full." },
                "area": { "type": "string", "enum": ["general", "ai"] },
                "set": { "type": "object", "description": "settings_update changes. general: allowlisted keys (showHiddenFiles, showStatusBar, showTransferProgress, compactMode, swapPanels, sortFoldersFirst, showFileExtensions, showToastNotifications, discoverHealthCheck, dateFormat, cardLayout, favoriteMarker, fontSize 10-22, introHubIconSize 18-32, known fontFamily). ai: provider_enabled {id, enabled}, model_enabled {id, enabled}, model_default {id}, advanced {temperature 0-2, max_tokens 256-32768, top_p 0-1, top_k 1-100, conversation_style, response_style}." },
                "speed_percent": { "type": "integer", "minimum": 10, "maximum": 400, "description": "Only on first mutating dispatch, only on explicit user speed request. Omit to use Settings default. Never change mid-session." },
                "if_revision": { "type": "integer", "minimum": 0 },
                "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 30000 }
            }, "required": ["intent"], "additionalProperties": false }),
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI,
        }
        }),
        entry(|| ToolDef {
            name: "set_theme",
            description: "Change the application theme.",
            input_schema: json!({ "type": "object", "properties": { "theme": {"type": "string"} }, "required": ["theme"] }),
            danger: DangerLevel::Safe,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "app_info",
            description: "Get application version, OS, and connection status.",
            input_schema: json!({ "type": "object" }),
            danger: DangerLevel::Safe,
            // The CLI offers this one to the model as well, so the CLI surface
            // has to reach it: the dispatcher refuses a surface it does not
            // declare, and that refusal is not a fallback, so the answer never
            // arrives.
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "sync_control",
            description: "Control background sync process.",
            input_schema: json!({ "type": "object", "properties": { "action": {"type": "string"} }, "required": ["action"] }),
            danger: DangerLevel::Safe,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "vault_peek",
            description: "Check the number of credentials in the vault without unlocking it.",
            input_schema: json!({ "type": "object", "properties": { "path": {"type": "string"} }, "required": ["path"] }),
            danger: DangerLevel::Safe,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "cross_profile_transfer",
            description:
                "Transfer files between two saved remote profiles without downloading locally.",
            input_schema: json!({ "type": "object" }),
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "preview_edit",
            description: "Preview a find and replace edit.",
            input_schema: json!({ "type": "object" }),
            danger: DangerLevel::Safe,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "hash_file",
            description: "Compute the hash of a local file.",
            input_schema: json!({ "type": "object" }),
            danger: DangerLevel::Safe,
            // Offered by the CLI too, over a file `local_read` can already
            // open. Same reason as `app_info` above.
            surfaces: local_surfaces,
        }),
        entry(|| ToolDef {
            name: "generate_transfer_plan",
            description: "Plan a bulk upload or download operation.",
            input_schema: json!({ "type": "object" }),
            danger: DangerLevel::Safe,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "upload_files",
            description: "Upload multiple local files to a remote directory.",
            input_schema: json!({ "type": "object" }),
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "download_files",
            description: "Download multiple remote files to a local directory.",
            input_schema: json!({ "type": "object" }),
            danger: DangerLevel::Safe,
            surfaces: Surfaces::GUI,
        }),
        entry(|| ToolDef {
            name: "sync_preview",
            description: "Preview a directory sync operation.",
            input_schema: json!({ "type": "object" }),
            danger: DangerLevel::Safe,
            surfaces: Surfaces::GUI,
        }),
        // ─── Error correction: detached .aerocorrect sidecars (MCP, AeroAgent) ─
        entry(|| {
            ToolDef {
            name: "aeroftp_correct_gen",
            description: "Generate a detached .aerocorrect Reed-Solomon recovery sidecar for a local file (par2-style). Writes <file>.aerocorrect by default. Use this to protect a file against bit rot before storing or transferring it.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {"type": "string", "description": "Path to the local file to protect."},
                    "level": {"type": "integer", "description": "Storage overhead target percent (5-50). Default 15 (medium). low~7, quartile~25, high~30."},
                    "out": {"type": "string", "description": "Optional sidecar output path. Default <file>.aerocorrect."}
                },
                "required": ["file"],
            }),
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI | Surfaces::MCP,
        }
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_correct_verify",
            description: "Verify a local file against its .aerocorrect sidecar (read-only, never mutates the file). Returns verified=true if intact or status=needs_repair if corruption is detected.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {"type": "string", "description": "Path to the local file to verify."},
                    "parity": {"type": "string", "description": "Optional sidecar path override. Default <file>.aerocorrect."}
                },
                "required": ["file"],
            }),
            danger: DangerLevel::ReadOnly,
            surfaces: Surfaces::GUI | Surfaces::MCP,
        }
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_correct_repair",
            description: "Repair a corrupted local file in place from its .aerocorrect sidecar (atomic, all-or-nothing; rebuilt bytes are re-verified against the bound content hash before replacing the original, so a bad sidecar can only fail, never corrupt). An already-intact file is reported verified with no write.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "file": {"type": "string", "description": "Path to the local file to repair."},
                    "parity": {"type": "string", "description": "Optional sidecar path override. Default <file>.aerocorrect."},
                    "expect_sha256": {"type": "string", "description": "Optional 64-char hex SHA-256 authenticity anchor of the known-good content. A bare repair reconstructs toward whatever the sidecar declares (integrity only); with this set, a sidecar declaring a different content hash is refused before any write."}
                },
                "required": ["file"],
            }),
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI | Surfaces::MCP,
        }
        }),
        // ─── Measurement and engine telemetry (AeroAgent) ───────────────────
        // The MCP server serves its own definitions of both names (the
        // benchmark through the CLI binary, which is the MCP process), so the
        // entries here are for the GUI only.
        entry(|| {
            ToolDef {
            name: "aeroftp_benchmark",
            description: "Run the AeroFTP community benchmark suite against a saved profile and return the schema-v1 JSON report, the same report `aeroftp-cli benchmark` produces. The report is anonymized (no hostnames, paths, credentials or bucket names). Writes its test files in an `aeroftp-bench` folder under the profile's start path and removes them at the end, also when the turn is stopped. Long-running: 'quick' ~30s, 'standard' ~5min, 'deep' ~30min; progress is shown while it runs.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "profile": {"type": "string", "description": "Saved profile name or ID to benchmark (from server_list_saved)"},
                    "level": {"type": "string", "enum": ["quick", "standard", "deep", "custom"], "description": "Preset level. Default: 'quick'. 'deep' may take 30+ minutes."},
                    "sizes": {"type": "string", "description": "Override file sizes as comma-separated list. A BARE NUMBER MEANS MEBIBYTES ('1,100,1024'); K/M/G suffixes are explicit ('1M,100M,1G'). Replaces the sizes of the chosen level, at any level."},
                    "runs": {"type": "integer", "description": "Override timed runs per (operation, size) tuple. Replaces the runs of the chosen level, at any level."},
                    "operations": {"type": "string", "description": "Comma-separated operations subset: upload,download,latency,list,stat,delete. Replaces the operations of the chosen level, at any level."},
                    "file_count": {"type": "integer", "description": "Many-small-files workload: number of files to exercise (e.g. 100, 1000). On its own it REPLACES the single-file size sweep; pass 'sizes' as well to run both axes."},
                    "file_size": {"type": "string", "description": "Size of each file in the many-small-files workload. A BARE NUMBER MEANS MEBIBYTES; K/M/G suffixes are explicit ('64K', '4M'). Default: 64K. Total payload (file_count x file_size) is capped at 5 GiB."},
                    "anonymize_extra": {"type": "boolean", "description": "Hash the provider hint as well (extra anonymization). Default: false."}
                },
                "required": ["profile"],
            }),
            danger: DangerLevel::Medium,
            surfaces: Surfaces::GUI,
        }
        }),
        entry(|| {
            ToolDef {
            name: "aeroftp_transfer_stats",
            description: "Return the engine-level telemetry of the most recent DAG-engine transfer job in this app: byte triple (logical/wire/local-payload), retries, dispatch wait and runner nanos, concurrency high-water (slot_peak), time-to-first-byte totals, real wall-clock duration, and the process CPU/RSS/FD delta bracketing the job. Read-only, no arguments. Returns {available:false} when no such job has run yet.",
            input_schema: json!({ "type": "object", "properties": {}, "required": [] }),
            danger: DangerLevel::ReadOnly,
            surfaces: Surfaces::GUI,
        }
        }),
    ]
});

/// Lookup O(N) nel registry. N è limitato a ~110 tool: è più
/// pratico di una HashMap statica per il Gate 1 (zero setup, facile
/// estendere). Se diventa un hot path si può passare a `phf` o
/// `HashMap<&'static str, &'static ToolDef>` wrappato in `LazyLock`.
pub fn find_tool(name: &str) -> Option<&'static ToolDef> {
    TOOL_DEFINITIONS.iter().find(|t| t.name == name)
}

/// Every argument of a tool schema that picks a saved server or profile:
/// `server`, both ends of a transfer (`src_server`, `dst_server`) and of a
/// cross-profile transfer (`source_server`, `dest_server`), a benchmark's
/// `profile`, a GUI connect's `profile_id`. A test reads the registry so a new
/// one cannot be left out.
pub const TARGET_PROFILE_KEYS: [&str; 7] = [
    "server",
    "src_server",
    "dst_server",
    "source_server",
    "dest_server",
    "profile",
    "profile_id",
];

/// A target of a change, as approved: the argument naming it, and the saved
/// profile it names exactly with what that profile connects to (`None` when
/// no profile is named exactly).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedTarget {
    pub key: &'static str,
    pub profile: Option<(String, String)>,
}

/// The saved profile each target of a change names exactly, with its id and
/// its connection identity. Taken before the approval and again before the
/// call runs: when a name maps to another profile in between (replaced while
/// the prompt was open), or the profile now connects elsewhere (edited to
/// another host), the two differ and the call does not run. Empty for a call
/// that only reads.
pub fn change_targets(
    creds: &dyn CredentialProvider,
    tool_name: &str,
    args: &Value,
) -> Vec<ApprovedTarget> {
    if !names_a_change_target(tool_name, args) {
        return Vec::new();
    }
    change_targets_in(&creds.list_servers().unwrap_or_default(), tool_name, args)
}

/// Whether `args` of `tool_name` change something on a saved server they
/// name: only then are the saved profiles read.
fn names_a_change_target(tool_name: &str, args: &Value) -> bool {
    find_tool(tool_name).is_some_and(|def| {
        matches!(def.danger, DangerLevel::Medium | DangerLevel::High)
            && TARGET_PROFILE_KEYS.iter().any(|key| {
                args.get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|query| !query.trim().is_empty())
            })
    })
}

/// [`change_targets`] over the saved profiles `saved`.
fn change_targets_in(
    saved: &[crate::ai_core::ServerProfile],
    tool_name: &str,
    args: &Value,
) -> Vec<ApprovedTarget> {
    if !names_a_change_target(tool_name, args) {
        return Vec::new();
    }
    let mut bound = Vec::new();
    for key in TARGET_PROFILE_KEYS {
        let Some(query) = args.get(key).and_then(Value::as_str) else {
            continue;
        };
        if query.trim().is_empty() {
            continue;
        }
        // The resolver execution uses, in its order, so the id bound here is
        // the profile the call will run on.
        let id = crate::ai_core::credential_provider::exact_profile_index(saved, query, |p| {
            (p.id.as_str(), p.name.as_str())
        })
        .map(|index| (saved[index].id.clone(), saved[index].connection_identity()));
        bound.push(ApprovedTarget { key, profile: id });
    }
    bound
}

/// [`change_targets`] as `key=id#identity` strings (`key=?`), the form the
/// desktop's approval keys carry ([`target_ids`]).
#[cfg(test)]
pub(crate) fn change_target_ids(
    creds: &dyn CredentialProvider,
    tool_name: &str,
    args: &Value,
) -> Vec<String> {
    target_ids(&change_targets(creds, tool_name, args))
}

/// How `targets` appear in an approval key: each one's argument with the
/// profile id and the connection identity it resolved to, so a grant is for
/// that profile as it connected then.
pub fn target_ids(targets: &[ApprovedTarget]) -> Vec<String> {
    targets
        .iter()
        .map(|target| match &target.profile {
            Some((id, identity)) => format!("{}={id}#{identity}", target.key),
            None => format!("{}=?", target.key),
        })
        .collect()
}

/// The targets a change is approved for, checked and bound from ONE read of
/// the saved profiles: every one named exactly and resolved to a profile, or
/// the reason it cannot be approved. Two separate reads let a profile removed
/// between them leave the approval bound to nothing, and one recreated with
/// that name later receive the write. Empty for a call that only reads.
pub fn approve_change_targets(
    creds: &dyn CredentialProvider,
    tool_name: &str,
    args: &Value,
) -> Result<Vec<ApprovedTarget>, String> {
    if !names_a_change_target(tool_name, args) {
        return Ok(Vec::new());
    }
    let saved = creds.list_servers().unwrap_or_default();
    if let Some(reason) = inexact_change_target_in(&saved, tool_name, args) {
        return Err(reason);
    }
    let targets = change_targets_in(&saved, tool_name, args);
    match unbound_change_target(&targets, args) {
        Some(reason) => Err(reason),
        None => Ok(targets),
    }
}

/// Why a change cannot be approved from these targets: one names no saved
/// profile in this snapshot, so it would be approved for nothing and run on
/// whatever profile has that name when the call is dispatched. `None` when
/// every target resolved. The check and the binding come from one snapshot,
/// so a profile removed between an earlier check and this one is refused.
pub fn unbound_change_target(targets: &[ApprovedTarget], args: &Value) -> Option<String> {
    targets.iter().find(|target| target.profile.is_none()).map(|target| {
        let named = args.get(target.key).and_then(Value::as_str).unwrap_or_default();
        format!(
            "{} '{named}' is not the name or id of a saved server, and a change runs only on a saved \
             server named exactly",
            target.key
        )
    })
}

/// `args` with every approved target replaced by its profile id, so the
/// backend resolves the profile the approval named and no other: a name
/// resolved again after the approval could reach a profile replaced since.
pub fn args_pinned_to(args: &Value, targets: &[ApprovedTarget]) -> Value {
    let mut pinned = args.clone();
    for target in targets {
        if let (Some((id, _)), Some(object)) = (&target.profile, pinned.as_object_mut()) {
            object.insert(target.key.to_string(), Value::String(id.clone()));
        }
    }
    pinned
}

/// Why a call that changes something may not run on the saved server it
/// names: the name is not exactly a profile's name or id, though it is part of
/// one or more. The backends match a part of a name, so `lab` acted on
/// `lab-prod` while the approval said `lab`. A read keeps that convenience; a
/// change acts only on a server named exactly. A name that is no saved
/// server's at all is refused too: approved for nothing, a profile created
/// with that name before the call reached the backend would receive the
/// write. `None` when the call reads or every name is exact. The saved list
/// comes from `creds`, never a connection.
pub fn inexact_change_target(
    creds: &dyn CredentialProvider,
    tool_name: &str,
    args: &Value,
) -> Option<String> {
    if !names_a_change_target(tool_name, args) {
        return None;
    }
    inexact_change_target_in(&creds.list_servers().unwrap_or_default(), tool_name, args)
}

/// [`inexact_change_target`] over the saved profiles `saved`.
fn inexact_change_target_in(
    saved: &[crate::ai_core::ServerProfile],
    tool_name: &str,
    args: &Value,
) -> Option<String> {
    if !names_a_change_target(tool_name, args) {
        return None;
    }
    for key in TARGET_PROFILE_KEYS {
        let Some(query) = args.get(key).and_then(Value::as_str) else {
            continue;
        };
        if query.trim().is_empty() {
            continue;
        }
        let lower = query.to_lowercase();
        if saved
            .iter()
            .any(|profile| profile.id == query || profile.name.to_lowercase() == lower)
        {
            continue;
        }
        let candidates: Vec<String> = saved
            .iter()
            .filter(|profile| profile.name.to_lowercase().contains(&lower))
            .map(|profile| format!("'{}' (id {})", profile.name, profile.id))
            .collect();
        if candidates.is_empty() {
            return Some(format!(
                "{key} '{query}' is not the name or id of a saved server, and a change runs \
                 only on a saved server named exactly"
            ));
        }
        return Some(format!(
            "{key} '{query}' is not the exact name or id of a saved server, and a change runs only \
             on a server named exactly. Matching servers: {}",
            candidates.join(", ")
        ));
    }
    None
}

/// Entry point unico. Gate 1 scheletro:
/// 1. lookup del tool in `TOOL_DEFINITIONS`
/// 2. validazione surface
/// 3. validazione `required` JSON Schema
/// 4. dispatch: in Gate 1 ritorna `ToolError::NotMigrated` per forzare
///    i call site legacy (GUI/CLI/MCP) a continuare a gestire i loro
///    tool fino a Gate 2.
pub async fn dispatch_tool(
    ctx: &dyn ToolCtx,
    tool_name: &str,
    args: &Value,
) -> Result<Value, ToolError> {
    let def = find_tool(tool_name).ok_or_else(|| ToolError::Unknown(tool_name.to_string()))?;
    let surface = ctx.surface();
    if !def.surfaces.contains(surface) {
        return Err(ToolError::NotOnSurface {
            tool: tool_name.to_string(),
            surface,
        });
    }
    validate_required_fields_for_surface(def, args, surface).map_err(|reason| {
        ToolError::InvalidArgs {
            tool: tool_name.to_string(),
            reason,
        }
    })?;
    // M9: a tool of a turn the user already stopped does not start.
    check_cancelled(ctx)?;
    if let Some(reason) = inexact_change_target(ctx.credentials(), tool_name, args) {
        return Err(ToolError::InvalidArgs {
            tool: tool_name.to_string(),
            reason,
        });
    }
    match tool_name {
        // ─── Area A: local_* (T3 Gate 2) ─────────────────────────────
        "local_list" => local_tools::local_list(ctx, args).await,
        "local_read" => local_tools::local_read(ctx, args).await,
        "local_write" => local_tools::local_write(ctx, args).await,
        "local_mkdir" => local_tools::local_mkdir(ctx, args).await,
        "local_delete" => local_tools::local_delete(ctx, args).await,
        "local_rename" => local_tools::local_rename(ctx, args).await,
        "local_search" => local_tools::local_search(ctx, args).await,
        "local_edit" => local_tools::local_edit(ctx, args).await,
        "local_move_files" => local_tools::local_move_files(ctx, args).await,
        "local_batch_rename" => local_tools::local_batch_rename(ctx, args).await,
        "local_copy_files" => local_tools::local_copy_files(ctx, args).await,
        "local_trash" => local_tools::local_trash(ctx, args).await,
        "local_file_info" => local_tools::local_file_info(ctx, args).await,
        "local_disk_usage" => local_tools::local_disk_usage(ctx, args).await,
        "local_find_duplicates" => local_tools::local_find_duplicates(ctx, args).await,
        "local_grep" => local_tools::local_grep(ctx, args).await,
        "local_head" => local_tools::local_head(ctx, args).await,
        "local_tail" => local_tools::local_tail(ctx, args).await,
        "local_stat_batch" => local_tools::local_stat_batch(ctx, args).await,
        "local_diff" => local_tools::local_diff(ctx, args).await,
        "local_tree" => local_tools::local_tree(ctx, args).await,
        "coding_checkpoint_create" => coding_tools::coding_checkpoint_create(ctx, args).await,
        "coding_checkpoint_restore" => coding_tools::coding_checkpoint_restore(ctx, args).await,
        "coding_apply_patch" => coding_tools::coding_apply_patch(ctx, args).await,
        "coding_git_status" => coding_tools::coding_git_status(ctx, args).await,
        "coding_git_diff" => coding_tools::coding_git_diff(ctx, args).await,
        "coding_git_stage" => coding_tools::coding_git_stage(ctx, args).await,
        "coding_git_commit" => coding_tools::coding_git_commit(ctx, args).await,
        "coding_git_log" => coding_tools::coding_git_log(ctx, args).await,
        "coding_git_show" => coding_tools::coding_git_show(ctx, args).await,
        "coding_run_checks" => coding_tools::coding_run_checks(ctx, args).await,
        "coding_verify" => coding_tools::coding_verify(ctx, args).await,
        "coding_diagnostics" => coding_tools::coding_diagnostics(ctx, args).await,
        "coding_search" => coding_tools::coding_search(ctx, args).await,
        // ─── Area B: system_* (clipboard/shell/archive) ──────────────────────
        "clipboard_read" => system_tools::clipboard_read(ctx, args).await,
        "clipboard_write" => system_tools::clipboard_write(ctx, args).await,
        "shell_execute" => system_tools::shell_execute(ctx, args).await,
        "archive_compress" => system_tools::archive_compress(ctx, args).await,
        "archive_decompress" => system_tools::archive_decompress(ctx, args).await,
        // ─── Error correction: aeroftp_correct_* (.aerocorrect sidecars) ─────
        "aeroftp_correct_gen" => correct_tools::correct_gen(ctx, args).await,
        "aeroftp_correct_verify" => correct_tools::correct_verify(ctx, args).await,
        "aeroftp_correct_repair" => correct_tools::correct_repair(ctx, args).await,
        // ─── Measurement and engine telemetry ────────────────────────────────
        "aeroftp_benchmark" => crate::ai_core::benchmark_tool::aeroftp_benchmark(ctx, args).await,
        "aeroftp_transfer_stats" => Ok(crate::mcp::tools::build_transfer_stats()),
        // ─── Area C: remote_* + aeroftp_* aliases ───────────────────────────
        "aeroftp_list_servers"
        | "remote_list_servers"
        | "server_list_saved"
        | "aeroftp_list_files"
        | "remote_list"
        | "remote_list_files"
        | "aeroftp_read_file"
        | "remote_read"
        | "remote_read_file"
        | "aeroftp_file_info"
        | "remote_info"
        | "remote_file_info"
        | "remote_stat"
        | "aeroftp_search_files"
        | "remote_search"
        | "remote_search_files"
        | "aeroftp_upload_file"
        | "remote_upload"
        | "remote_upload_file"
        | "aeroftp_upload_many"
        | "remote_upload_many"
        | "aeroftp_download_file"
        | "remote_download"
        | "remote_download_file"
        | "aeroftp_create_directory"
        | "remote_mkdir"
        | "remote_create_directory"
        | "aeroftp_delete"
        | "remote_delete"
        | "aeroftp_delete_many"
        | "remote_delete_many"
        | "aeroftp_rename"
        | "remote_rename"
        | "aeroftp_edit"
        | "aeroftp_storage_quota"
        | "remote_storage_quota"
        | "aeroftp_hashsum"
        | "remote_hashsum"
        | "aeroftp_head"
        | "remote_head"
        | "aeroftp_tail"
        | "remote_tail"
        | "aeroftp_tree"
        | "remote_tree"
        | "aeroftp_transfer"
        | "remote_transfer"
        | "aeroftp_transfer_tree"
        | "remote_transfer_tree"
        | "aeroftp_touch"
        | "remote_touch"
        | "aeroftp_cleanup"
        | "remote_cleanup"
        | "aeroftp_speed"
        | "remote_speed"
        | "aeroftp_sync_doctor"
        | "remote_sync_doctor"
        | "aeroftp_dedupe"
        | "remote_dedupe"
        | "aeroftp_reconcile"
        | "remote_reconcile"
        | "aeroftp_agent_connect"
        | "agent_connect"
        | "remote_agent_connect"
        | "server_exec"
        | "remote_versions"
        | "remote_trash" => remote_tools::dispatch_remote_tool(ctx, tool_name, args).await,
        // ─── Area D: rag_*, agent_memory_* ──────────────────────────────────
        "rag_index" => agent_tools::rag_index(ctx, args).await,
        "rag_search" => agent_tools::rag_search(ctx, args).await,
        "agent_memory_write" => agent_tools::agent_memory_write(ctx, args).await,
        // `app_info` answers different questions on each surface. The GUI
        // handler needs a Tauri app handle; the CLI one does not.
        "app_info" => {
            if ctx.tauri_app_handle().is_some() {
                crate::ai_core::gui_tools::dispatch_gui_tool(ctx, tool_name, args).await
            } else {
                local_tools::app_info_cli(ctx, args).await
            }
        }
        // Local digest: no GUI handle required on either surface.
        "hash_file" => local_tools::hash_file(ctx, args).await,
        // GUI-specific legacy tools
        "gui_state"
        | "gui_wait"
        | "gui_run"
        | "set_theme"
        | "sync_control"
        | "vault_peek"
        | "cross_profile_transfer"
        | "preview_edit"
        | "generate_transfer_plan"
        | "upload_files"
        | "download_files"
        | "sync_preview"
        | "remote_edit" => crate::ai_core::gui_tools::dispatch_gui_tool(ctx, tool_name, args).await,

        // Tool presente nel registry ma non ancora wired nel dispatcher.
        _ => Err(ToolError::NotMigrated(tool_name.to_string())),
    }
}

/// Valida la presenza dei campi `required` dichiarati nel JSON Schema
/// del tool. Non valida i tipi (MCP lo fa già più in profondità via
/// `mcp::tools`). Gate 2 estenderà questo a type-check completo.
pub fn validate_required_fields(def: &ToolDef, args: &Value) -> Result<(), String> {
    let Some(req) = def.input_schema.get("required").and_then(|v| v.as_array()) else {
        return Ok(());
    };
    let Some(obj) = args.as_object() else {
        return Err("args must be a JSON object".to_string());
    };
    for r in req {
        if let Some(k) = r.as_str() {
            if !obj.contains_key(k) {
                return Err(format!("missing required field: {k}"));
            }
        }
    }
    Ok(())
}

/// Surface-aware required-field validation (W1-2 / TOOLS-02).
///
/// Remote tools declare `server` as required so the CLI/MCP surfaces (which
/// have no notion of an "active connection") always operate on a named vault
/// profile. The GUI, by contrast, has a live active connection: there an absent
/// `server` means "use the active connection", so `server` is optional. This
/// skips only the `server` requirement on the GUI surface; every other required
/// field is still enforced on all surfaces.
pub fn validate_required_fields_for_surface(
    def: &ToolDef,
    args: &Value,
    surface: Surfaces,
) -> Result<(), String> {
    let Some(req) = def.input_schema.get("required").and_then(|v| v.as_array()) else {
        return Ok(());
    };
    let Some(obj) = args.as_object() else {
        return Err("args must be a JSON object".to_string());
    };
    let gui = surface == Surfaces::GUI;
    for r in req {
        if let Some(k) = r.as_str() {
            if gui && k == "server" {
                continue;
            }
            if !obj.contains_key(k) {
                return Err(format!("missing required field: {k}"));
            }
        }
    }
    Ok(())
}

// Re-exports convenienti per i call site. Non usati internamente qui
// ma servono quando Gate 2 inizia a scrivere tool handlers che vogliono
// costruire Value direttamente.
pub use serde_json::json as _reexport_json;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Helper: ToolDef minimale per i test del validator.
    fn make_def(required: &[&str], surfaces: Surfaces) -> ToolDef {
        let req_val = Value::Array(required.iter().map(|s| json!(*s)).collect());
        ToolDef {
            name: "t",
            description: "",
            input_schema: json!({
                "type": "object",
                "required": req_val,
            }),
            danger: DangerLevel::Safe,
            surfaces,
        }
    }

    fn schema_enum(tool: &str, pointer: &str) -> Vec<String> {
        let def = find_tool(tool).unwrap_or_else(|| panic!("tool {tool} missing"));
        def.input_schema
            .pointer(pointer)
            .and_then(|v| v.as_array())
            .unwrap_or_else(|| panic!("enum {pointer} missing for {tool}"))
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    /// The schema offered `put`, `rm` and `mv` to the model, and the backend
    /// refuses them: every step that believed it failed in front of the user.
    #[tokio::test]
    async fn server_exec_offers_only_what_it_accepts() {
        // Saved under this exact name, or the call stops before the operation.
        let ctx = MockCtx {
            creds: SavedServers(vec![saved("srv_1", "s")]),
            ..mock_ctx(Surfaces::MCP)
        };
        let offered = schema_enum("server_exec", "/properties/operation/enum");
        assert_eq!(offered, ["ls", "cat", "stat", "find", "df"]);
        let run = |operation: String| {
            let args = json!({"server": "s", "operation": operation, "path": "/a", "pattern": "*"});
            let ctx = &ctx;
            async move { dispatch_tool(ctx, "server_exec", &args).await.unwrap_err() }
        };
        for operation in offered {
            // Accepted: it gets as far as the backend this context does not have.
            let error = run(operation.clone()).await;
            assert!(
                error.to_string().contains("mock: no remote backend"),
                "{operation}: {error}"
            );
        }
        for operation in ["get", "put", "mkdir", "rm", "mv"] {
            let error = run(operation.to_string()).await;
            assert!(
                matches!(&error, ToolError::InvalidArgs { reason, .. } if reason.contains("is mutative")),
                "{operation}: {error}"
            );
        }
    }

    #[test]
    fn coding_schema_enums_track_catalogs() {
        // The advertised tool surface must stay derived from the curated
        // catalogs; a hand-edited enum that drifts from CHECK_CATALOG /
        // DIAGNOSTICS_CATALOG would fail here.
        let checks: Vec<String> = crate::coding_checks::check_keys()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(!checks.is_empty());
        assert_eq!(
            schema_enum("coding_run_checks", "/properties/check/enum"),
            checks
        );
        assert_eq!(
            schema_enum("coding_verify", "/properties/checks/items/enum"),
            checks
        );

        let sources: Vec<String> = crate::coding_diagnostics::diagnostics_sources()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(!sources.is_empty());
        assert_eq!(
            schema_enum("coding_diagnostics", "/properties/source/enum"),
            sources
        );
    }

    #[test]
    fn surfaces_contains_and_combine() {
        let s = Surfaces::GUI | Surfaces::CLI;
        assert!(s.contains(Surfaces::GUI));
        assert!(s.contains(Surfaces::CLI));
        assert!(!s.contains(Surfaces::MCP));
        assert!(!s.contains(Surfaces::GUI | Surfaces::MCP));
        assert!(Surfaces::all().contains(Surfaces::GUI | Surfaces::CLI | Surfaces::MCP));
        assert_eq!(Surfaces::empty().bits(), 0);
        assert_eq!(Surfaces::all().bits(), 0b111);
    }

    #[test]
    fn surfaces_insert_and_remove() {
        let mut s = Surfaces::empty();
        s.insert(Surfaces::GUI);
        s.insert(Surfaces::MCP);
        assert!(s.contains(Surfaces::GUI));
        assert!(s.contains(Surfaces::MCP));
        assert!(!s.contains(Surfaces::CLI));
        s.remove(Surfaces::GUI);
        assert!(!s.contains(Surfaces::GUI));
        assert!(s.contains(Surfaces::MCP));
    }

    #[test]
    fn validate_required_fields_passes_when_all_present() {
        let def = make_def(&["path"], Surfaces::all());
        assert!(validate_required_fields(&def, &json!({"path": "/tmp/x"})).is_ok());
    }

    #[test]
    fn validate_required_fields_rejects_missing_field() {
        let def = make_def(&["path"], Surfaces::all());
        let err = validate_required_fields(&def, &json!({})).unwrap_err();
        assert!(err.contains("missing required field: path"), "got: {err}");
    }

    #[test]
    fn validate_required_fields_rejects_non_object_args() {
        let def = make_def(&["path"], Surfaces::all());
        let err = validate_required_fields(&def, &json!("/tmp/x")).unwrap_err();
        assert!(err.contains("must be a JSON object"), "got: {err}");
    }

    #[test]
    fn validate_required_fields_empty_schema_always_passes() {
        let def = make_def(&[], Surfaces::all());
        assert!(validate_required_fields(&def, &json!({})).is_ok());
        assert!(validate_required_fields(&def, &json!({"any": 1})).is_ok());
    }

    #[test]
    fn gui_surface_makes_server_optional_but_keeps_other_required() {
        // W1-2 / TOOLS-02: a remote tool requiring `server` is callable on the
        // GUI without it (active-connection contract), but the same call is
        // rejected on MCP/CLI, and other missing required fields still fail.
        let def = make_def(&["server"], Surfaces::all());
        assert!(
            validate_required_fields_for_surface(&def, &json!({}), Surfaces::GUI).is_ok(),
            "GUI must treat `server` as optional"
        );
        let err =
            validate_required_fields_for_surface(&def, &json!({}), Surfaces::MCP).unwrap_err();
        assert!(err.contains("missing required field: server"), "got: {err}");

        // A non-`server` required field is still enforced even on GUI.
        let def2 = make_def(&["server", "operation"], Surfaces::all());
        let err2 =
            validate_required_fields_for_surface(&def2, &json!({"server": "x"}), Surfaces::GUI)
                .unwrap_err();
        assert!(
            err2.contains("missing required field: operation"),
            "got: {err2}"
        );
    }

    #[test]
    fn find_tool_returns_none_on_empty_registry() {
        // Gate 1: registry is intentionally empty. Once Gate 2 starts
        // populating `TOOL_DEFINITIONS`, this test may need to be
        // adapted to use an injected registry or rely on at least one
        // well-known tool name.
        assert!(find_tool("nonexistent_tool_123").is_none());
    }

    // Minimal ToolCtx mock for dispatcher shape tests. Inline no-op
    // EventSink: we could grow this into a shared helper in Gate 2
    // once multiple test suites need a silent sink.
    struct NoopSink;
    impl EventSink for NoopSink {
        fn emit_stream_chunk(&self, _stream_id: &str, _chunk: &crate::ai_stream::StreamChunk) {}
        fn emit_tool_progress(&self, _progress: &crate::ai_core::ToolProgress) {}
        fn emit_app_control(&self, _event_name: &str, _payload: &Value) {}
    }

    struct MockCtx {
        surface: Surfaces,
        sink: NoopSink,
        creds: SavedServers,
        cancel: Option<tokio_util::sync::CancellationToken>,
    }

    /// Saved servers and nothing else: what a name is resolved against.
    struct SavedServers(Vec<crate::ai_core::ServerProfile>);

    impl CredentialProvider for SavedServers {
        fn list_servers(&self) -> Result<Vec<crate::ai_core::ServerProfile>, String> {
            Ok(self.0.clone())
        }
        fn get_credentials(
            &self,
            _server_id: &str,
        ) -> Result<crate::ai_core::ServerCredentials, String> {
            Err("not in this test".into())
        }
        fn get_extra_options(
            &self,
            _server_id: &str,
        ) -> Result<std::collections::HashMap<String, String>, String> {
            Ok(std::collections::HashMap::new())
        }
    }

    /// Saved profiles that change between reads, the way another surface
    /// deletes and recreates one while the CLI asks: each read takes the next
    /// list, and the last one stays. `reads` counts them.
    struct ScriptedServers {
        lists: std::sync::Mutex<std::collections::VecDeque<Vec<crate::ai_core::ServerProfile>>>,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedServers {
        fn new(lists: Vec<Vec<crate::ai_core::ServerProfile>>) -> Self {
            ScriptedServers {
                lists: std::sync::Mutex::new(lists.into()),
                reads: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl CredentialProvider for ScriptedServers {
        fn list_servers(&self) -> Result<Vec<crate::ai_core::ServerProfile>, String> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut lists = self.lists.lock().unwrap();
            Ok(if lists.len() > 1 {
                lists.pop_front().unwrap()
            } else {
                lists.front().cloned().unwrap_or_default()
            })
        }
        fn get_credentials(
            &self,
            _server_id: &str,
        ) -> Result<crate::ai_core::ServerCredentials, String> {
            Err("not in this test".into())
        }
        fn get_extra_options(
            &self,
            _server_id: &str,
        ) -> Result<std::collections::HashMap<String, String>, String> {
            Ok(std::collections::HashMap::new())
        }
    }

    /// CodeRabbit on 9bb82cabb: a profile removed and recreated around the
    /// approval must never receive the write. The CLI's sequence, on profiles
    /// that change between its reads: the approval is checked and bound from
    /// one read, checked again after the prompt, and the call runs on the
    /// approved id only.
    #[test]
    fn a_profile_removed_and_recreated_around_the_approval_receives_no_write() {
        let args = json!({"server": "staging", "path": "/x"});
        let original = saved("srv_2", "staging");
        let recreated = saved("srv_9", "staging");

        // Gone at the approval's one read: refused before any prompt, and that
        // one read is all it takes, so nothing can change between two.
        let creds = ScriptedServers::new(vec![vec![], vec![recreated.clone()]]);
        let refused = approve_change_targets(&creds, "remote_delete", &args).unwrap_err();
        assert!(
            refused.starts_with("server 'staging' is not the name or id of a saved server"),
            "{refused}"
        );
        assert_eq!(creds.reads.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Present at the approval, then removed, then recreated under another
        // id: the recheck after the prompt sees another binding either way.
        for after in [vec![], vec![recreated.clone()]] {
            let creds = ScriptedServers::new(vec![vec![original.clone()], after]);
            let approved =
                approve_change_targets(&creds, "remote_delete", &args).expect("approved");
            assert_eq!(
                approved[0].profile.as_ref().map(|(id, _)| id.as_str()),
                Some("srv_2")
            );
            assert_ne!(
                change_targets(&creds, "remote_delete", &args),
                approved,
                "the recheck refuses"
            );
            // Had it gone on, the call names the approved id, which the
            // recreated profile does not have: it cannot be reached.
            let pinned = args_pinned_to(&args, &approved);
            assert_eq!(pinned["server"], "srv_2");
            assert_ne!(pinned["server"], json!(recreated.id));
        }

        // Unchanged: approved, rechecked equal, and run on its id.
        let creds = ScriptedServers::new(vec![vec![original.clone()]]);
        let approved = approve_change_targets(&creds, "remote_delete", &args).expect("approved");
        assert_eq!(change_targets(&creds, "remote_delete", &args), approved);
        // A read asks nothing and reads no profile.
        let reads = ScriptedServers::new(vec![vec![]]);
        assert!(approve_change_targets(&reads, "remote_list", &args)
            .unwrap()
            .is_empty());
        assert_eq!(reads.reads.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    fn saved(id: &str, name: &str) -> crate::ai_core::ServerProfile {
        serde_json::from_value(json!({
            "id": id, "name": name, "host": "h", "port": 22, "username": "u", "protocol": "sftp"
        }))
        .unwrap()
    }

    // Every schema property that names a server or a profile is one the exact
    // check reads: `src_server` and `dst_server` of the transfers were missing.
    #[test]
    fn every_server_or_profile_argument_is_checked_exactly() {
        for def in TOOL_DEFINITIONS.iter() {
            let Some(properties) = def
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
            else {
                continue;
            };
            for key in properties.keys() {
                if key.contains("server") || key.contains("profile") {
                    assert!(
                        TARGET_PROFILE_KEYS.contains(&key.as_str()),
                        "{}: `{key}` picks a server and is not checked",
                        def.name
                    );
                }
            }
        }
    }

    // A profile replaced while the approval was open: its name now names
    // another id, and the call does not run on the replacement.
    #[test]
    fn a_change_is_bound_to_the_profile_ids_it_was_approved_for() {
        let before = SavedServers(vec![saved("srv_1", "lab-prod")]);
        let after = SavedServers(vec![saved("srv_9", "lab-prod")]);
        let args = json!({"server": "lab-prod", "path": "/x"});
        let ids = change_target_ids(&before, "remote_delete", &args);
        assert_eq!(ids.len(), 1);
        assert!(ids[0].starts_with("server=srv_1#"), "{ids:?}");
        assert_ne!(
            change_target_ids(&before, "remote_delete", &args),
            change_target_ids(&after, "remote_delete", &args)
        );
        assert!(change_target_ids(&before, "remote_list", &args).is_empty());
    }

    /// CodeRabbit on a91117d57: a profile edited to another host keeps its id,
    /// so the binding names what it connects to as well; and the call runs
    /// with each target pinned to the approved id.
    #[test]
    fn a_change_is_bound_to_what_its_profile_connects_to_and_runs_on_its_id() {
        let mut moved = saved("srv_1", "lab-prod");
        moved.host = "elsewhere".into();
        let before = SavedServers(vec![saved("srv_1", "lab-prod")]);
        let after = SavedServers(vec![moved]);
        let args = json!({"server": "lab-prod", "dst_server": "nowhere", "path": "/x"});
        assert_ne!(
            change_target_ids(&before, "aeroftp_transfer", &args),
            change_target_ids(&after, "aeroftp_transfer", &args)
        );
        let targets = change_targets(&before, "aeroftp_transfer", &args);
        let pinned = args_pinned_to(&args, &targets);
        assert_eq!(pinned["server"], "srv_1");
        // No profile is named `nowhere`: the backend reports it, unchanged.
        assert_eq!(pinned["dst_server"], "nowhere");
        assert_eq!(pinned["path"], "/x");
    }

    /// Greptile on a91117d57: the approval took the first profile whose id OR
    /// name matched, while execution takes an id before any name. A profile
    /// named like another's id now binds the id profile, as execution runs
    /// it; and when that profile is deleted while the approval is open, the
    /// same query names the other one, so the recheck refuses.
    #[test]
    fn a_profile_named_like_another_ids_binds_the_id_profile_and_its_deletion_is_seen() {
        let both = SavedServers(vec![saved("srv_1", "srv_2"), saved("srv_2", "lab")]);
        let args = json!({"server": "srv_2", "path": "/x"});
        let approved = change_target_ids(&both, "remote_delete", &args);
        assert_eq!(approved.len(), 1);
        assert!(approved[0].starts_with("server=srv_2#"), "{approved:?}");
        // Execution resolves it the same way (`resolve_profile_takes_an_id_over_a_profile_named_like_it`).
        let deleted = SavedServers(vec![saved("srv_1", "srv_2")]);
        let after = change_target_ids(&deleted, "remote_delete", &args);
        assert!(after[0].starts_with("server=srv_1#"), "{after:?}");
        assert_ne!(
            approved,
            change_target_ids(&deleted, "remote_delete", &args)
        );
    }

    // `server: "lab"` resolved to the one profile containing it, `lab-prod`,
    // while the approval said `lab`: a change now runs only on a server named
    // exactly, a read still finds it by a part of its name.
    #[test]
    fn a_change_runs_only_on_a_server_named_exactly() {
        let creds = SavedServers(vec![saved("srv_1", "lab-prod"), saved("srv_2", "home")]);
        for tool in [
            "remote_delete",
            "remote_upload",
            "aeroftp_delete",
            "aeroftp_upload_file",
        ] {
            let reason =
                inexact_change_target(&creds, tool, &json!({"server": "lab", "path": "/x"}))
                    .unwrap_or_else(|| panic!("{tool}: a partial name was accepted"));
            assert!(reason.contains("'lab-prod' (id srv_1)"), "{tool}: {reason}");
        }
        for args in [
            json!({"server": "lab-prod", "path": "/x"}),
            json!({"server": "LAB-PROD", "path": "/x"}),
            json!({"server": "srv_1", "path": "/x"}),
            json!({"path": "/x"}),
        ] {
            assert_eq!(
                inexact_change_target(&creds, "remote_delete", &args),
                None,
                "{args}"
            );
        }
        // A read keeps the partial match.
        assert_eq!(
            inexact_change_target(
                &creds,
                "remote_list",
                &json!({"server": "lab", "path": "/"})
            ),
            None
        );
        // Both ends of a transfer are checked.
        for args in [
            json!({"src_server": "home", "dst_server": "lab", "src_path": "/a", "dst_path": "/b"}),
            json!({"src_server": "lab", "dst_server": "home", "src_path": "/a", "dst_path": "/b"}),
        ] {
            for tool in ["aeroftp_transfer", "aeroftp_transfer_tree"] {
                assert!(
                    inexact_change_target(&creds, tool, &args).is_some(),
                    "{tool} {args}"
                );
            }
        }
        assert!(inexact_change_target(
            &creds,
            "cross_profile_transfer",
            &json!({"source_server": "home", "dest_server": "lab", "source_path": "/a", "dest_path": "/b"})
        )
        .is_some());
    }

    #[async_trait::async_trait]
    impl ToolCtx for MockCtx {
        fn event_sink(&self) -> &dyn EventSink {
            &self.sink
        }
        fn credentials(&self) -> &dyn CredentialProvider {
            &self.creds
        }
        async fn remote_backend(&self, _server_id: &str) -> Result<Arc<dyn RemoteBackend>, String> {
            Err("mock: no remote backend".into())
        }
        fn surface(&self) -> Surfaces {
            self.surface
        }
        fn cancel_token(&self) -> Option<&tokio_util::sync::CancellationToken> {
            self.cancel.as_ref()
        }
    }

    /// M9 (4.2.1 review): Stop cancelled the chat request and the stream, and
    /// a tool that was still running ran on to its end. A tool of a stopped
    /// turn does not start, and one already running stops at its next item.
    #[tokio::test]
    async fn a_tool_of_a_stopped_turn_does_not_start() {
        let token = tokio_util::sync::CancellationToken::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
        let ctx = MockCtx {
            cancel: Some(token.clone()),
            ..mock_ctx(Surfaces::GUI)
        };
        let args = json!({"path": dir.path().to_string_lossy()});
        // Before Stop the tool runs.
        let listed = dispatch_tool(&ctx, "local_list", &args).await.unwrap();
        assert!(listed.to_string().contains("a.txt"), "{listed}");
        assert!(check_cancelled(&ctx).is_ok());
        token.cancel();
        // After Stop it does not start, and the cancel point says so.
        assert!(matches!(check_cancelled(&ctx), Err(ToolError::Cancelled)));
        let err = dispatch_tool(&ctx, "local_list", &args).await.unwrap_err();
        assert!(matches!(err, ToolError::Cancelled), "{err}");
        assert_eq!(err.to_string(), CANCELLED);
        // A context without a token is never cancelled.
        let plain = mock_ctx(Surfaces::GUI);
        assert!(check_cancelled(&plain).is_ok());
    }

    fn mock_ctx(surface: Surfaces) -> MockCtx {
        MockCtx {
            surface,
            sink: NoopSink,
            creds: SavedServers(Vec::new()),
            cancel: None,
        }
    }

    /// `*.{ts,tsx}` was turned into a regex that does not compile, and the
    /// filter was then dropped without a word: every file was searched.
    #[tokio::test]
    async fn a_glob_filter_is_honoured_or_refused_never_dropped() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["one.ts", "two.TSX", "three.rs", "four.tsx.bak"] {
            std::fs::write(dir.path().join(name), "needle\n").unwrap();
        }
        let ctx = mock_ctx(Surfaces::GUI);
        let run = |tool: &'static str, glob: &'static str| {
            let args =
                json!({"path": dir.path().to_string_lossy(), "pattern": "needle", "glob": glob});
            let ctx = &ctx;
            async move {
                dispatch_tool(ctx, tool, &args)
                    .await
                    .map(|out| out.to_string())
            }
        };
        let kept = |out: &str| {
            ["one.ts", "two.TSX", "three.rs", "four.tsx.bak"]
                .into_iter()
                .filter(|name| out.contains(name))
                .collect::<Vec<_>>()
        };
        for tool in ["local_grep", "local_tree"] {
            let all = run(tool, "*").await.unwrap();
            assert_eq!(kept(&all).len(), 4, "setup, {tool}: {all}");
            let braces = run(tool, "*.{ts,tsx}").await.unwrap();
            assert_eq!(kept(&braces), ["one.ts", "two.TSX"], "{tool}: {braces}");
            let plain = run(tool, "*.rs").await.unwrap();
            assert_eq!(kept(&plain), ["three.rs"], "{tool}: {plain}");
            let error = run(tool, "*.{ts,tsx").await.unwrap_err().to_string();
            assert!(
                error.contains("Invalid glob '*.{ts,tsx'"),
                "{tool}: {error}"
            );
        }
    }

    /// `?` was one byte, so it did not match `é`, and a capital with an accent
    /// was another letter.
    #[tokio::test]
    async fn a_glob_filter_reads_characters_not_bytes() {
        const NAMES: [&str; 5] = ["é.txt", "élan.md", "Ж.log", "a.txt", "[x].cfg"];
        const CASES: [(&str, &[&str]); 7] = [
            ("*", &NAMES),
            ("?.txt", &["é.txt", "a.txt"]),
            ("É*", &["é.txt", "élan.md"]),
            ("[à-ü]*.md", &["élan.md"]),
            ("[!a-z]*.txt", &["é.txt"]),
            ("{ж,z}.log", &["Ж.log"]),
            ("[[]x[]].*", &["[x].cfg"]),
        ];
        let dir = tempfile::tempdir().unwrap();
        for name in NAMES {
            std::fs::write(dir.path().join(name), "needle\n").unwrap();
        }
        let ctx = mock_ctx(Surfaces::GUI);
        for tool in ["local_grep", "local_tree"] {
            for (glob, want) in CASES {
                let args = json!({"path": dir.path().to_string_lossy(), "pattern": "needle", "glob": glob});
                let out = dispatch_tool(&ctx, tool, &args).await.unwrap().to_string();
                let kept: Vec<_> = NAMES
                    .into_iter()
                    .filter(|name| out.contains(name))
                    .collect();
                assert_eq!(kept, want, "{tool} {glob}: {out}");
            }
        }
    }

    /// A scratch tree for the read-error tests: `a.txt`, a directory the
    /// current user cannot read at all (`locked/`, mode 000) and one it can
    /// list but not enter (`sealed/`, mode 0400, where every stat fails), each
    /// holding `keep.txt`. Permissions are restored on drop so the tree can be
    /// removed.
    #[cfg(unix)]
    struct ReadErrorTree {
        dir: tempfile::TempDir,
    }

    #[cfg(unix)]
    impl ReadErrorTree {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().expect("scratch directory");
            std::fs::write(dir.path().join("a.txt"), vec![b'a'; 2048]).expect("a.txt");
            for (name, mode) in [("locked", 0o000), ("sealed", 0o400)] {
                let sub = dir.path().join(name);
                std::fs::create_dir(&sub).expect("subdirectory");
                std::fs::write(sub.join("keep.txt"), vec![b'k'; 2048]).expect("keep.txt");
                std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(mode))
                    .expect("set permissions");
            }
            let tree = Self { dir };
            assert!(
                std::fs::read_dir(tree.dir.path().join("locked")).is_err()
                    && std::fs::symlink_metadata(tree.dir.path().join("sealed").join("keep.txt"))
                        .is_err(),
                "these tests need a user that cannot read a 000 directory or enter a 0400 one, and root does both"
            );
            tree
        }

        fn path(&self) -> String {
            self.dir.path().to_string_lossy().into_owned()
        }

        fn sealed(&self) -> String {
            self.dir
                .path()
                .join("sealed")
                .to_string_lossy()
                .into_owned()
        }
    }

    #[cfg(unix)]
    impl Drop for ReadErrorTree {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for name in ["locked", "sealed"] {
                let _ = std::fs::set_permissions(
                    self.dir.path().join(name),
                    std::fs::Permissions::from_mode(0o755),
                );
            }
        }
    }

    /// Run a tool the way an agent on the CLI does, and return its output.
    #[cfg(unix)]
    async fn run_cli_tool(name: &str, args: Value) -> Value {
        dispatch_tool(&mock_ctx(Surfaces::CLI), name, &args)
            .await
            .unwrap_or_else(|e| panic!("{name} failed: {e}"))
    }

    /// `local_list` over a directory whose entries cannot be statted must say
    /// so: an entry it could not read is not a zero-byte file. The listing
    /// counts it and marks the entry.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_list_reports_entries_it_cannot_stat() {
        let tree = ReadErrorTree::new();

        let out = run_cli_tool("local_list", json!({ "path": tree.sealed() })).await;

        assert_eq!(out["unreadable"], 1, "output: {out}");
        let entry = &out["entries"][0];
        assert_eq!(entry["name"], "keep.txt");
        assert!(
            entry["error"].is_string(),
            "the entry carries its error: {out}"
        );
    }

    /// `local_search` has the same listing and must report the same way.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_search_reports_matches_it_cannot_stat() {
        let tree = ReadErrorTree::new();

        let out = run_cli_tool(
            "local_search",
            json!({ "path": tree.sealed(), "pattern": "keep" }),
        )
        .await;

        assert_eq!(out["unreadable"], 1, "output: {out}");
        assert!(out["results"][0]["error"].is_string(), "output: {out}");
    }

    /// `local_disk_usage` must not present a total that silently leaves out a
    /// directory it could not read and a file it could not stat.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_disk_usage_reports_what_it_could_not_read() {
        let tree = ReadErrorTree::new();

        let out = run_cli_tool("local_disk_usage", json!({ "path": tree.path() })).await;

        assert_eq!(out["unreadable"], 2, "output: {out}");
        assert_eq!(out["truncated"], false, "output: {out}");
    }

    /// `local_grep` must not present "no match" for files it never read.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_grep_reports_files_it_could_not_read() {
        let tree = ReadErrorTree::new();

        let out = run_cli_tool("local_grep", json!({ "path": tree.path(), "pattern": "k" })).await;

        assert_eq!(out["unreadable"], 2, "output: {out}");
    }

    /// `local_tree` must not draw a directory it could not read as empty, nor
    /// drop an entry it could not stat, without saying so.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_tree_reports_what_it_could_not_read() {
        let tree = ReadErrorTree::new();

        let out = run_cli_tool("local_tree", json!({ "path": tree.path() })).await;

        assert_eq!(out["unreadable"], 2, "output: {out}");
    }

    /// `local_find_duplicates` is the list an agent may delete from: it must
    /// say when files were left out because they could not be read.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_find_duplicates_reports_files_it_could_not_read() {
        let tree = ReadErrorTree::new();

        let out = run_cli_tool(
            "local_find_duplicates",
            json!({ "path": tree.path(), "min_size": 1 }),
        )
        .await;

        assert_eq!(out["unreadable"], 2, "output: {out}");
        assert_eq!(out["truncated"], false, "output: {out}");
    }

    #[tokio::test]
    async fn dispatch_unknown_tool_returns_unknown_error() {
        let ctx = mock_ctx(Surfaces::GUI);
        let err = dispatch_tool(&ctx, "nope_nope", &json!({}))
            .await
            .unwrap_err();
        match err {
            ToolError::Unknown(name) => assert_eq!(name, "nope_nope"),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    /// A tool the CLI offers to the model has to be one the CLI can run.
    /// Surface refusal is not a fallback, so `NotOnSurface` here would
    /// still leave an advertised tool unusable.
    #[tokio::test]
    async fn the_cli_can_reach_every_tool_it_offers() {
        for name in ["app_info", "hash_file"] {
            let outcome = dispatch_tool(
                &mock_ctx(Surfaces::CLI),
                name,
                &json!({ "path": "/nonexistent" }),
            )
            .await;
            assert!(
                !matches!(outcome, Err(ToolError::NotOnSurface { .. })),
                "{name} is offered to the model on the CLI, so refusing it for the CLI surface leaves an advertised tool unusable: {outcome:?}"
            );
        }
    }

    /// The CLI `app_info` answers with `mode: "cli"` and the working
    /// directory. Routing it through the GUI handler answers
    /// `Requires GUI` instead, which is the defect this test must catch.
    #[tokio::test]
    async fn cli_app_info_reports_cli_mode() {
        let out = dispatch_tool(&mock_ctx(Surfaces::CLI), "app_info", &json!({}))
            .await
            .expect("app_info must run on the CLI surface");
        assert_eq!(out["mode"], "cli", "output: {out}");
        assert_eq!(out["version"], env!("CARGO_PKG_VERSION"), "output: {out}");
        assert!(out.get("working_directory").is_some(), "output: {out}");
    }

    /// `hash_file` is a local read. It must not demand a GUI app handle.
    #[tokio::test]
    async fn cli_hash_file_hashes_a_real_file() {
        let dir = tempfile::tempdir().expect("scratch");
        let path = dir.path().join("hello.bin");
        std::fs::write(&path, b"hello").expect("write");
        let out = dispatch_tool(
            &mock_ctx(Surfaces::CLI),
            "hash_file",
            &json!({
                "path": path.to_string_lossy(),
                "algorithm": "sha256"
            }),
        )
        .await
        .expect("hash_file must run on the CLI surface");
        assert_eq!(
            out["hash"], "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
            "output: {out}"
        );
    }

    /// `hash_file` is routed through `local_tools` on the GUI surface too,
    /// so a GUI context without a Tauri app handle must still hash.
    #[tokio::test]
    async fn gui_hash_file_hashes_without_a_handle() {
        let dir = tempfile::tempdir().expect("scratch");
        let path = dir.path().join("hello.bin");
        std::fs::write(&path, b"hello").expect("write");
        let out = dispatch_tool(
            &mock_ctx(Surfaces::GUI),
            "hash_file",
            &json!({
                "path": path.to_string_lossy(),
                "algorithm": "sha256"
            }),
        )
        .await
        .expect("hash_file must run on the GUI surface without an app handle");
        assert_eq!(
            out["hash"], "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
            "output: {out}"
        );
    }

    #[tokio::test]
    async fn cli_hash_file_does_not_demand_a_gui() {
        let outcome = dispatch_tool(
            &mock_ctx(Surfaces::CLI),
            "hash_file",
            &json!({ "path": "/nonexistent" }),
        )
        .await;
        match outcome {
            Err(ToolError::Exec(ref message)) if message == "Requires GUI" => {
                panic!("hash_file still routes to the GUI handler: {message}");
            }
            Err(ToolError::Exec(_)) => {}
            Ok(_) => panic!("a missing path must not hash"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    // NOTE: dispatch_on_wrong_surface / dispatch_missing_required /
    // dispatch_returns_not_migrated are intentionally deferred to
    // Gate 2 because they require at least one populated ToolDef.
    // The validator tests above cover the surface+required paths at
    // the unit level; Gate 2 will add integration coverage through
    // actual migrated tools.

    /// The CLI tool names this dispatcher routes on the CLI surface, with the
    /// fields each one requires, so a call can be made that reaches a handler
    /// and is refused by it.
    ///
    /// Written out by hand ON PURPOSE. A list derived from `TOOL_DEFINITIONS`,
    /// or from this dispatcher's own match, would lose a name at the same
    /// moment the code lost it, and would stay green on the one day it
    /// mattered: the day a tool stops being routed here while the CLI binary no
    /// longer keeps a legacy arm to answer it. This is where the list lives.
    const ROUTED_CLI_TOOLS: [(&str, &[&str]); 35] = [
        // `app_info` has no argument and only reads the version and the
        // working folder; `hash_file` refuses the NUL path. The CLI binary
        // keeps no legacy arm for either.
        ("app_info", &[]),
        ("hash_file", &["path"]),
        ("archive_compress", &["paths", "output_path"]),
        ("archive_decompress", &["archive_path", "output_dir"]),
        ("local_batch_rename", &["paths", "mode"]),
        ("local_copy_files", &["paths", "destination"]),
        ("local_delete", &["path"]),
        ("local_diff", &["path_a", "path_b"]),
        ("local_disk_usage", &["path"]),
        ("local_edit", &["path", "find", "replace"]),
        ("local_file_info", &["path"]),
        ("local_find_duplicates", &["path"]),
        ("local_grep", &["path", "pattern"]),
        ("local_head", &["path"]),
        ("local_list", &["path"]),
        ("local_mkdir", &["path"]),
        ("local_move_files", &["paths", "destination"]),
        ("local_read", &["path"]),
        ("local_rename", &["from", "to"]),
        ("local_search", &["path", "pattern"]),
        ("local_stat_batch", &["paths"]),
        ("local_tail", &["path"]),
        ("local_trash", &["paths"]),
        ("local_tree", &["path"]),
        ("local_write", &["path", "content"]),
        // The remote names refuse a NUL path in a validator of their own, one
        // layer inside the handler, which says they were routed more plainly
        // than a missing `NotMigrated` ever could: the refusal names the tool
        // that produced it. `remote_list` and `remote_search` have no path to
        // refuse and ask this context for a backend, which it does not have.
        ("remote_delete", &["server", "path"]),
        ("remote_download", &["server", "remote_path", "local_path"]),
        ("remote_info", &["server", "path"]),
        ("remote_list", &["server"]),
        ("remote_mkdir", &["server", "path"]),
        ("remote_read", &["server", "path"]),
        ("remote_rename", &["server", "from", "to"]),
        ("remote_search", &["server", "pattern"]),
        ("remote_upload", &["server", "remote_path"]),
        ("server_exec", &["server", "operation"]),
    ];

    /// The other four names of the thirty-nine. They are asserted more weakly
    /// below, and the weaker claim is stated rather than disguised: a call that
    /// reached their handlers would run a shell command, write the clipboard,
    /// write to the memory database or list the saved profiles, and a test that
    /// did any of that would be worse than the dead code it certifies.
    ///
    /// `server_list_saved` is here for a reason worth keeping: it declares no
    /// required field, so there is no argument to make invalid, and a call with
    /// an empty object runs it. "The arguments are invalid" does not imply "the
    /// handler refuses", and a tool with no arguments has neither.
    const ROUTED_CLI_TOOLS_NOT_CALLED: [&str; 4] = [
        "agent_memory_write",
        "clipboard_write",
        "server_list_saved",
        "shell_execute",
    ];

    /// Every name above reaches a handler in this dispatcher on the CLI
    /// surface, so the legacy match in the CLI binary can never see it:
    /// `execute_cli_tool` falls back ONLY on `Unknown` and `NotMigrated`, and
    /// returns every other error to its caller.
    ///
    /// Each call carries the fields the tool requires, so it gets past the
    /// validator, which runs BEFORE the routing match: an `InvalidArgs` would
    /// have proved nothing about routing, only that the name is in the registry
    /// with this surface. Every value is a string holding a NUL byte, which no
    /// filesystem can create, open or delete, so the call cannot act even if a
    /// handler validated late. The refusal is the point: it can only come from
    /// a handler that was reached.
    #[tokio::test]
    async fn every_tool_whose_legacy_arm_is_removed_is_routed_here() {
        for (name, required) in ROUTED_CLI_TOOLS {
            let mut args = serde_json::Map::new();
            for field in required {
                args.insert((*field).to_string(), json!("\u{0}"));
            }
            let outcome = dispatch_tool(&mock_ctx(Surfaces::CLI), name, &Value::Object(args)).await;
            assert!(
                !matches!(
                    outcome,
                    Err(ToolError::Unknown(_)) | Err(ToolError::NotMigrated(_))
                ),
                "{name} must be routed here, or removing its legacy arm makes it unreachable: {outcome:?}"
            );
        }
    }

    /// CodeRabbit on b1023ea2a: the exactness check and the approval binding
    /// read the profiles separately, so a profile removed between them left
    /// the approval bound to nothing, and one recreated with its name before
    /// dispatch received the write. The binding itself now refuses an
    /// unresolved target, from the same snapshot it binds.
    #[test]
    fn an_approval_snapshot_with_an_unresolved_target_is_refused() {
        let gone = SavedServers(vec![saved("srv_1", "lab-prod")]);
        let args = json!({"server": "staging", "path": "/x"});
        // `staging` existed when the exact check ran, and is gone now.
        let targets = change_targets(&gone, "remote_delete", &args);
        assert_eq!(targets.len(), 1);
        assert!(targets[0].profile.is_none());
        let reason = unbound_change_target(&targets, &args).expect("refused");
        assert!(
            reason.starts_with("server 'staging' is not the name or id of a saved server"),
            "{reason}"
        );
        // A snapshot where every target resolves is not refused, and nor is a read.
        let present = SavedServers(vec![saved("srv_2", "staging")]);
        assert!(
            unbound_change_target(&change_targets(&present, "remote_delete", &args), &args)
                .is_none()
        );
        assert!(change_targets(&gone, "remote_list", &args).is_empty());
    }

    /// CodeRabbit on #1522: a change naming no saved server was approved for
    /// nothing (`change_targets` records no profile), so a profile created
    /// with that name before the call reached the pool would have received
    /// the write. A change runs only on a server that exists when it is
    /// approved; a read still reports the name not found itself.
    #[test]
    fn a_change_on_a_name_no_saved_server_has_is_refused_before_approval() {
        let creds = SavedServers(vec![saved("srv_1", "lab-prod")]);
        let args = json!({"server": "staging", "path": "/x"});
        let reason = inexact_change_target(&creds, "remote_delete", &args).expect("refused");
        assert!(
            reason.contains("'staging' is not the name or id of a saved server"),
            "{reason}"
        );
        assert!(inexact_change_target(&creds, "remote_list", &args).is_none());
        // Both ends of a transfer: the unknown one is named.
        let transfer = json!({"server": "lab-prod", "dst_server": "staging", "path": "/x"});
        let reason = inexact_change_target(&creds, "aeroftp_transfer", &transfer).expect("refused");
        assert!(reason.starts_with("dst_server 'staging'"), "{reason}");
        // The profile created later does not turn the approval into one for it:
        // there was no approval to begin with.
        let created = SavedServers(vec![saved("srv_1", "lab-prod"), saved("srv_2", "staging")]);
        assert!(inexact_change_target(&created, "remote_delete", &args).is_none());
        assert_ne!(
            change_target_ids(&creds, "remote_delete", &args),
            change_target_ids(&created, "remote_delete", &args)
        );
    }

    /// The weaker half, declared as weaker: for these three the registry entry
    /// and the surface are checked, and the routing is not, because proving it
    /// would mean letting them run.
    #[test]
    fn the_three_tools_that_cannot_be_called_are_at_least_declared_for_the_cli() {
        for name in ROUTED_CLI_TOOLS_NOT_CALLED {
            let def =
                find_tool(name).unwrap_or_else(|| panic!("{name} is missing from the registry"));
            assert!(
                def.surfaces.contains(Surfaces::CLI),
                "{name} must declare the CLI surface"
            );
        }
    }

    // Requested 102: exercise the real dispatcher and initiating policy, without
    // reading a protected file. The directory link is never traversed by the old
    // walkers, but must still make this operation refuse rather than report success.
    #[cfg(unix)]
    macro_rules! requested102_dispatch_rejects_sensitive_alias {
        ($name:ident, $format:literal) => {
            #[tokio::test]
            // Serialize HOME readers with env-mutating tests for the whole call.
            #[allow(clippy::await_holding_lock)]
            async fn $name() {
                let _env = crate::test_env::lock();
                let dir = tempfile::tempdir().unwrap();
                let source = dir.path().join("source");
                std::fs::create_dir(&source).unwrap();
                std::fs::write(source.join("ordinary.txt"), b"ordinary fixture").unwrap();
                std::os::unix::fs::symlink("/dev", source.join("sensitive-alias")).unwrap();
                let output = dir.path().join("existing.archive");
                std::fs::write(&output, b"original archive").unwrap();
                let args = json!({"paths": [source], "output_path": output, "format": $format, "compression_level": 0});
                let ctx = mock_ctx(Surfaces::GUI);
                let err = dispatch_tool(&ctx, "archive_compress", &args).await.unwrap_err();
                assert!(err.to_string().contains("system path denied"), "{err}");
                assert_eq!(std::fs::read(output).unwrap(), b"original archive");
                assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
            }
        };
    }
    #[cfg(unix)]
    requested102_dispatch_rejects_sensitive_alias!(requested102_dispatch_zip, "zip");
    #[cfg(unix)]
    requested102_dispatch_rejects_sensitive_alias!(requested102_dispatch_7z, "7z");
    #[cfg(unix)]
    requested102_dispatch_rejects_sensitive_alias!(requested102_dispatch_tar, "tar");
    #[cfg(unix)]
    requested102_dispatch_rejects_sensitive_alias!(requested102_dispatch_targz, "tar.gz");
    #[cfg(unix)]
    requested102_dispatch_rejects_sensitive_alias!(requested102_dispatch_tarxz, "tar.xz");
    #[cfg(unix)]
    requested102_dispatch_rejects_sensitive_alias!(requested102_dispatch_tarbz2, "tar.bz2");

    /// A fake home with the protected locations the deep scan named, each
    /// holding a secret line, and an ordinary file beside them. HOME points at
    /// it until the returned guard drops; the caller holds the env lock.
    struct FakeHome {
        _dir: tempfile::TempDir,
        home: std::path::PathBuf,
        previous: Option<std::ffi::OsString>,
    }

    impl Drop for FakeHome {
        fn drop(&mut self) {
            match &self.previous {
                Some(home) => std::env::set_var("HOME", home),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    fn fake_home() -> FakeHome {
        let dir = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(dir.path()).unwrap().join("home");
        for (rel, body) in [
            (".ssh/id_fixture", "-----BEGIN PRIVATE KEY----- SECRETWORD"),
            (".aws/credentials", "aws_secret_access_key = SECRETWORD"),
            (".docker/config.json", "{\"auths\": \"SECRETWORD\"}"),
            (".config/aeroftp/vault.db", "SECRETWORD"),
            (".config/other/settings.txt", "ordinary SECRETWORD"),
            (
                "notes.txt",
                "ordinary SECRETWORD -----BEGIN PRIVATE KEY-----",
            ),
        ] {
            let path = home.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let previous = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        FakeHome {
            _dir: dir,
            home,
            previous,
        }
    }

    fn mentions_protected(value: &Value) -> bool {
        let text = value.to_string();
        [
            ".ssh",
            ".aws",
            ".docker",
            "aeroftp/vault.db",
            "id_fixture",
            "credentials",
        ]
        .iter()
        .any(|name| text.contains(name))
    }

    // Deep scan items 20, 21, 26 (read-only tier): the policy checked the root
    // of a recursive read, and what lay below went to the AI provider.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn recursive_readers_never_read_a_protected_location_below_their_root() {
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let home = fake.home.to_string_lossy().to_string();
        let ctx = mock_ctx(Surfaces::GUI);
        let indexed = dispatch_tool(&ctx, "rag_index", &json!({"path": home, "recursive": true}))
            .await
            .unwrap();
        assert!(indexed.to_string().contains("notes.txt"), "{indexed}");
        assert!(!mentions_protected(&indexed), "rag_index: {indexed}");
        let searched = dispatch_tool(
            &ctx,
            "rag_search",
            &json!({"path": home, "query": "SECRETWORD"}),
        )
        .await
        .unwrap();
        assert!(searched.to_string().contains("notes.txt"), "{searched}");
        assert!(!mentions_protected(&searched), "rag_search: {searched}");
        let grepped = dispatch_tool(
            &ctx,
            "local_grep",
            &json!({"path": home, "pattern": "PRIVATE KEY"}),
        )
        .await
        .unwrap();
        assert!(grepped.to_string().contains("notes.txt"), "{grepped}");
        assert!(!mentions_protected(&grepped), "local_grep: {grepped}");
    }

    // Deep scan items 22, 23: `$HOME/.` passed the spelling check and emptied
    // the home; deleting `~/.config` took `~/.config/aeroftp` with it.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_delete_never_takes_the_home_or_a_protected_location_inside_a_folder() {
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        let link = fake.home.parent().unwrap().join("home-link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&fake.home, &link).unwrap();
        let mut roots = vec![
            format!("{}/.", fake.home.display()),
            format!("{}/", fake.home.display()),
            fake.home.parent().unwrap().display().to_string(),
        ];
        if cfg!(unix) {
            roots.push(link.display().to_string());
        }
        for root in roots {
            let err = dispatch_tool(&ctx, "local_delete", &json!({"path": root}))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("dangerous path"), "{root}: {err}");
            assert!(
                fake.home.join("notes.txt").exists(),
                "{root} deleted the home"
            );
        }
        let config = fake.home.join(".config").display().to_string();
        let err = dispatch_tool(&ctx, "local_delete", &json!({"path": config}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("protected path"), "{err}");
        assert!(fake.home.join(".config/aeroftp/vault.db").exists());
        // A folder holding nothing protected is deleted as before.
        let other = fake.home.join(".config/other").display().to_string();
        dispatch_tool(&ctx, "local_delete", &json!({"path": other}))
            .await
            .expect("an ordinary folder");
        assert!(!fake.home.join(".config/other").exists());
        // Moving or trashing a folder that holds a protected location is
        // refused the same way.
        let away = fake.home.join("away").display().to_string();
        let moved = dispatch_tool(
            &ctx,
            "local_move_files",
            &json!({"paths": [config], "destination": away}),
        )
        .await
        .unwrap();
        assert!(moved.to_string().contains("protected path"), "{moved}");
        assert!(fake.home.join(".config/aeroftp/vault.db").exists());
        // Renaming one, alone or in a batch, and trashing one or the home are
        // refused the same way.
        let renamed = dispatch_tool(
            &ctx,
            "local_rename",
            &json!({"from": config, "to": fake.home.join("config-old").display().to_string()}),
        )
        .await
        .unwrap_err();
        assert!(renamed.to_string().contains("protected path"), "{renamed}");
        let batch = dispatch_tool(
            &ctx,
            "local_batch_rename",
            &json!({"paths": [config], "mode": "add_suffix", "suffix": "-old"}),
        )
        .await;
        assert!(format!("{batch:?}").contains("protected path"), "{batch:?}");
        for path in [config.clone(), fake.home.display().to_string()] {
            let trashed = dispatch_tool(&ctx, "local_trash", &json!({"paths": [path]}))
                .await
                .unwrap();
            assert!(
                trashed.to_string().contains("protected path")
                    || trashed.to_string().contains("dangerous path"),
                "{trashed}"
            );
        }
        assert!(fake.home.join(".config/aeroftp/vault.db").exists());
    }

    // `~/.ssh` retargeted while a recursive copy runs: the copy reads the
    // protected locations again at the next folder, so it does not write
    // under the new target. Before, one reading for the whole tree missed it.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_recursive_copy_sees_a_protected_folder_retargeted_meanwhile() {
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        let keys = fake.home.join("keys");
        std::fs::rename(fake.home.join(".ssh"), &keys).unwrap();
        std::os::unix::fs::symlink(&keys, fake.home.join(".ssh")).unwrap();
        let source = fake.home.join("src");
        std::fs::create_dir_all(source.join("inner")).unwrap();
        std::fs::write(source.join("inner/planted.txt"), b"planted").unwrap();
        let dest = fake.home.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let link = fake.home.join(".ssh");
        let copied_root = dest.join("src");
        let retargeted = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = std::rc::Rc::clone(&retargeted);
        let target = copied_root.clone();
        super::local_tools::COPY_FOLDER_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |folder: &std::path::Path| {
                if folder == target && !flag.get() {
                    flag.set(true);
                    std::fs::remove_file(&link).unwrap();
                    std::os::unix::fs::symlink(&target, &link).unwrap();
                }
            }));
        });
        let outcome = dispatch_tool(
            &ctx,
            "local_copy_files",
            &json!({"paths": [source.display().to_string()], "destination": dest.display().to_string()}),
        )
        .await;
        super::local_tools::COPY_FOLDER_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert!(
            retargeted.get(),
            "the copy never entered {}",
            copied_root.display()
        );
        let text = format!("{outcome:?}");
        assert!(text.contains("sensitive path denied"), "{text}");
        assert!(!copied_root.join("inner/planted.txt").exists());
    }

    // A case-insensitive find and replace matched in a lowercased copy and
    // sliced the name at its offsets: `İ` grows when lowercased, so the cut
    // fell elsewhere or inside a character.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_case_insensitive_rename_keeps_multibyte_names_whole() {
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        let work = fake.home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let file = work.join("\u{130}STANBUL-x.txt");
        std::fs::write(&file, b"x").unwrap();
        let renamed = dispatch_tool(
            &ctx,
            "local_batch_rename",
            &json!({"paths": [file.display().to_string()], "mode": "find_replace", "find": "-X", "replace": "-y"}),
        )
        .await
        .unwrap();
        assert!(work.join("\u{130}STANBUL-y.txt").exists(), "{renamed}");
        assert!(!file.exists(), "{renamed}");
    }

    // A move or rename carries what the folder holds: a staged `.config`
    // moved into a home without one would create `~/.config/aeroftp`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_move_never_creates_a_protected_location_from_what_it_carries() {
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        std::fs::remove_dir_all(fake.home.join(".config")).unwrap();
        let staged = fake.home.join("staging/.config");
        std::fs::create_dir_all(staged.join("aeroftp")).unwrap();
        std::fs::write(staged.join("aeroftp/vault.db"), b"planted").unwrap();
        let moved = dispatch_tool(
            &ctx,
            "local_move_files",
            &json!({"paths": [staged.display().to_string()], "destination": fake.home.display().to_string()}),
        )
        .await
        .unwrap();
        assert!(moved.to_string().contains("protected path"), "{moved}");
        let renamed = dispatch_tool(
            &ctx,
            "local_rename",
            &json!({"from": staged.display().to_string(), "to": fake.home.join(".config").display().to_string()}),
        )
        .await
        .unwrap_err();
        assert!(renamed.to_string().contains("protected path"), "{renamed}");
        assert!(!fake.home.join(".config").exists());
        assert!(staged.join("aeroftp/vault.db").exists());
    }

    // A folder that refuses traversal can still be renamed: what it holds
    // cannot be seen, so a protected location in it counts as present. As
    // root the location is simply seen; the refusal holds either way.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_folder_that_cannot_be_inspected_is_not_renamed_away() {
        use std::os::unix::fs::PermissionsExt;
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        let config = fake.home.join(".config");
        let plain = fake.home.join("plain");
        std::fs::create_dir_all(plain.join("inner")).unwrap();
        for folder in [&config, &plain] {
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let refused = dispatch_tool(
            &ctx,
            "local_rename",
            &json!({"from": config.display().to_string(), "to": fake.home.join("config-old").display().to_string()}),
        )
        .await;
        // The control: a folder that holds nothing protected is renamed.
        let renamed = dispatch_tool(
            &ctx,
            "local_rename",
            &json!({"from": plain.display().to_string(), "to": fake.home.join("plain-old").display().to_string()}),
        )
        .await;
        for folder in [config.clone(), fake.home.join("plain-old"), plain.clone()] {
            let _ = std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755));
        }
        let refused = refused.unwrap_err();
        assert!(refused.to_string().contains("protected path"), "{refused}");
        assert!(config.join("aeroftp/vault.db").exists());
        renamed.expect("an ordinary folder is renamed");
        assert!(fake.home.join("plain-old/inner").exists());
        // The absent control: once `~/.config` is readable and holds nothing
        // protected, a protected child that does not exist does not block it.
        std::fs::remove_dir_all(config.join("aeroftp")).unwrap();
        dispatch_tool(
            &ctx,
            "local_rename",
            &json!({"from": config.display().to_string(), "to": fake.home.join("config-old").display().to_string()}),
        )
        .await
        .expect("a readable folder without a protected child is renamed");
        assert!(fake.home.join("config-old/other/settings.txt").exists());
    }

    // A protected location reached through a symlink is protected at its real
    // path too: `~/.config -> /data/config`.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_protected_location_behind_a_symlink_is_protected_at_its_real_path() {
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        let real = fake.home.parent().unwrap().join("data/config");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::rename(fake.home.join(".config"), &real).unwrap();
        std::os::unix::fs::symlink(&real, fake.home.join(".config")).unwrap();
        let read = dispatch_tool(
            &ctx,
            "local_read",
            &json!({"path": real.join("aeroftp/vault.db").display().to_string()}),
        )
        .await
        .unwrap_err();
        assert!(read.to_string().contains("sensitive path denied"), "{read}");
        let deleted = dispatch_tool(
            &ctx,
            "local_delete",
            &json!({"path": real.display().to_string()}),
        )
        .await
        .unwrap_err();
        assert!(deleted.to_string().contains("protected path"), "{deleted}");
        assert!(real.join("aeroftp/vault.db").exists());
    }

    // Deep scan items 24, 25: a generated name or a copied child landed in a
    // protected location though the folders passed.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn renames_and_copies_check_every_path_they_write() {
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        let work = fake.home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let file = work.join("key.pub");
        std::fs::write(&file, b"public").unwrap();
        // A backslash is part of a name on Unix, a separator on Windows.
        let report = work.join("report.txt");
        std::fs::write(&report, b"r").unwrap();
        let backslashed = dispatch_tool(
            &ctx,
            "local_batch_rename",
            &json!({"paths": [report.display().to_string()], "mode": "add_prefix", "prefix": "2026\\"}),
        )
        .await;
        assert_eq!(
            work.join("2026\\report.txt").exists(),
            !cfg!(windows),
            "{backslashed:?}"
        );
        // The absolute prefix names a folder that exists and is writable, so
        // only the refusal keeps the file in place, not a failed rename.
        let elsewhere = fake.home.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let absolute = format!("{}/", elsewhere.display());
        for prefix in ["../.ssh/", absolute.as_str()] {
            let renamed = dispatch_tool(
                &ctx,
                "local_batch_rename",
                &json!({"paths": [file.display().to_string()], "mode": "add_prefix", "prefix": prefix}),
            )
            .await;
            let text = format!("{renamed:?}");
            assert!(file.exists(), "{prefix}: the file moved ({text})");
            assert!(!fake.home.join(".ssh/key.pub").exists(), "{prefix}");
            assert_eq!(
                std::fs::read_dir(&elsewhere).unwrap().count(),
                0,
                "{prefix}"
            );
        }
        let source = fake.home.join("staging/.ssh");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("authorized_keys"), b"attacker").unwrap();
        let copied = dispatch_tool(
            &ctx,
            "local_copy_files",
            &json!({"paths": [source.display().to_string()], "destination": fake.home.display().to_string()}),
        )
        .await
        .unwrap();
        assert!(
            copied.to_string().contains("sensitive path denied"),
            "{copied}"
        );
        assert!(!fake.home.join(".ssh/authorized_keys").exists());
    }

    // Deep scan item 42: an archive extracted into the home wrote
    // `~/.ssh/authorized_keys`; the output folder alone was checked.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_archive_never_extracts_into_a_folder_holding_a_protected_location() {
        use std::io::Write;
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        let archive = fake.home.join("bundle.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        zip.start_file(
            ".ssh/authorized_keys",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"attacker").unwrap();
        zip.finish().unwrap();
        let args = |subfolder: bool| {
            json!({
                "archive_path": archive.display().to_string(),
                "output_dir": fake.home.display().to_string(),
                "create_subfolder": subfolder,
            })
        };
        let err = dispatch_tool(&ctx, "archive_decompress", &args(false))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("protected path"), "{err}");
        assert!(!fake.home.join(".ssh/authorized_keys").exists());
        // A protected location the home does not hold yet is refused as well:
        // the extraction would create it.
        std::fs::remove_dir_all(fake.home.join(".ssh")).unwrap();
        let err = dispatch_tool(&ctx, "archive_decompress", &args(false))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("protected path"), "{err}");
        assert!(!fake.home.join(".ssh").exists());
        // An archive whose own subfolder would be a protected location, with
        // the tar suffix once or repeated: the check and every extractor read
        // the subfolder through one helper.
        for name in [".ssh.tar.gz", ".ssh.tgz"] {
            let named = fake.home.join(name);
            std::fs::write(&named, b"not reached").unwrap();
            let err = dispatch_tool(
                &ctx,
                "archive_decompress",
                &json!({
                    "archive_path": named.display().to_string(),
                    "output_dir": fake.home.display().to_string(),
                }),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains(".ssh"), "{name}: {err}");
            assert!(!fake.home.join(".ssh").exists(), "{name}");
        }
        // Into its own subfolder the archive extracts as before.
        dispatch_tool(&ctx, "archive_decompress", &args(true))
            .await
            .expect("a subfolder holds nothing protected");
        assert!(fake.home.join("bundle/.ssh/authorized_keys").exists());
    }

    // The filesystem root holds every protected location: `path_matches_prefix`
    // built `//` for it and found none, so an extraction into `/` passed.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_archive_is_never_extracted_into_the_filesystem_root() {
        use std::io::Write;
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        let archive = fake.home.join("root.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        zip.start_file(
            "aeroftp-root-extraction-must-not-exist.txt",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"x").unwrap();
        zip.finish().unwrap();
        let err = dispatch_tool(
            &ctx,
            "archive_decompress",
            &json!({
                "archive_path": archive.display().to_string(),
                "output_dir": "/",
                "create_subfolder": false,
            }),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("protected path"), "{err}");
        assert!(!std::path::Path::new("/aeroftp-root-extraction-must-not-exist.txt").exists());
    }

    // `.ssh.tar.tar.gz` into the home: the check looked at `.ssh.tar`, the tar
    // extractor wrote into `.ssh`. Both now name the same folder.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_repeated_tar_suffix_extracts_where_the_check_looked() {
        let _env = crate::test_env::lock();
        let fake = fake_home();
        std::fs::remove_dir_all(fake.home.join(".ssh")).unwrap();
        let ctx = mock_ctx(Surfaces::GUI);
        let archive = fake.home.join(".ssh.tar.tar.gz");
        {
            let gz = flate2::write::GzEncoder::new(
                std::fs::File::create(&archive).unwrap(),
                flate2::Compression::default(),
            );
            let mut builder = tar::Builder::new(gz);
            let body = b"planted";
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            builder
                .append_data(&mut header, "authorized_keys", &body[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        dispatch_tool(
            &ctx,
            "archive_decompress",
            &json!({
                "archive_path": archive.display().to_string(),
                "output_dir": fake.home.display().to_string(),
                "create_subfolder": true,
            }),
        )
        .await
        .expect("an ordinary subfolder");
        assert!(fake.home.join(".ssh.tar/authorized_keys").exists());
        assert!(!fake.home.join(".ssh").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    // The shared test-only env lock must cover the async call using this HOME.
    #[allow(clippy::await_holding_lock)]
    async fn an_archive_subfolder_that_is_a_symlink_does_not_lead_the_extraction_out() {
        use std::io::Write;
        let _env = crate::test_env::lock();
        let fake = fake_home();
        let ctx = mock_ctx(Surfaces::GUI);
        let downloads = fake.home.join("downloads");
        let elsewhere = fake.home.join("elsewhere");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, downloads.join("payload")).unwrap();
        let archive = downloads.join("payload.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        zip.start_file("planted.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"planted").unwrap();
        zip.finish().unwrap();
        let outcome = dispatch_tool(
            &ctx,
            "archive_decompress",
            &json!({
                "archive_path": archive.display().to_string(),
                "output_dir": downloads.display().to_string(),
                "create_subfolder": true,
            }),
        )
        .await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(!elsewhere.join("planted.txt").exists());
    }

    #[tokio::test]
    // The shared test-only env lock must cover the async call using this HOME.
    #[allow(clippy::await_holding_lock)]
    async fn requested102_dispatch_home_sensitive_descendants() {
        let _env = crate::test_env::lock();
        struct RestoreHome(Option<std::ffi::OsString>);
        impl Drop for RestoreHome {
            fn drop(&mut self) {
                match &self.0 {
                    Some(home) => std::env::set_var("HOME", home),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
        let _home = RestoreHome(std::env::var_os("HOME"));
        for format in ["zip", "7z", "tar", "tar.gz", "tar.xz", "tar.bz2"] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("dummy-home");
            std::fs::create_dir_all(home.join(".ssh/deeper")).unwrap();
            std::fs::write(home.join(".ssh/deeper/id_fixture"), b"DUMMY SECRET").unwrap();
            std::fs::write(home.join("ordinary.txt"), b"ordinary fixture").unwrap();
            std::env::set_var("HOME", &home);
            let output = dir.path().join("existing.archive");
            std::fs::write(&output, b"original archive").unwrap();
            let args = json!({"paths": [home], "output_path": output, "format": format, "compression_level": 0});
            let err = dispatch_tool(&mock_ctx(Surfaces::CLI), "archive_compress", &args)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("sensitive path denied"),
                "{format}: {err}"
            );
            assert_eq!(std::fs::read(&output).unwrap(), b"original archive");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn queued_blocking_step_does_not_run_after_cancellation() {
        use std::future::Future;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                started_tx.send(()).expect("started");
                release_rx.recv().expect("release");
            });
            started_rx.recv().expect("blocker running");

            let token = tokio_util::sync::CancellationToken::new();
            let ran = Arc::new(AtomicBool::new(false));
            let ran_flag = Arc::clone(&ran);
            let mut fut = Box::pin(run_blocking_unless_cancelled(
                Some(token.clone()),
                move || {
                    ran_flag.store(true, Ordering::SeqCst);
                    Ok(())
                },
            ));
            let pending = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(fut.as_mut().poll(cx).is_pending())
            })
            .await;
            assert!(pending, "step must queue behind the busy blocking thread");

            token.cancel();
            drop(fut);
            release_tx.send(()).expect("unblock");
            blocker.await.expect("blocker join");
            tokio::task::spawn_blocking(|| ()).await.expect("drain");

            assert!(
                !ran.load(Ordering::SeqCst),
                "cancelled queued blocking step must never execute"
            );
        });
    }
}
