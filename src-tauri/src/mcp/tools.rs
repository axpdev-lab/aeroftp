//! MCP tool definitions and dispatch
//!
//! Curated tool catalog that provides unique value: remote file and sync
//! operations that MCP clients don't have natively: plus pool introspection
//! tools (`aeroftp_close_connection`) and composite tree operations
//! (`aeroftp_sync_tree`, `aeroftp_check_tree`).
//!
//! Excludes local tools (local_list, shell_execute, etc.) that clients already have.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use crate::mcp::notifier::McpNotifier;
use crate::mcp::pool::ConnectionPool;
use crate::mcp::security::{self, RateCategory};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

/// A single progress sample sent to the notifier consumer task.
/// Using a concrete type rather than a boxed future lets the consumer
/// coalesce and throttle without allocating per event.
type ProgressSample = (u64, Option<u64>, String);

/// Drain progress samples from a bounded channel and forward them to the
/// notifier. Runs until every sender drops: at which point the channel
/// closes and the task exits naturally.
fn spawn_progress_consumer(notifier: McpNotifier, mut rx: mpsc::Receiver<ProgressSample>) {
    tokio::spawn(async move {
        while let Some((sent, total_opt, msg)) = rx.recv().await {
            notifier.send_progress(sent, total_opt, Some(msg)).await;
        }
    });
}

/// Drop-semantics helper for a `tokio::sync::mpsc::Sender` used as a
/// progress sink. `try_send` is intentional: if the consumer is slow,
/// samples are dropped (the notifier has its own throttle, so coalescing
/// is safe). Never spawn one task per sample.
#[inline]
fn push_progress(tx: &mpsc::Sender<ProgressSample>, sample: ProgressSample) {
    let _ = tx.try_send(sample);
}

/// Timestamp when the MCP process first touched this module. Used by
/// `aeroftp_mcp_info` to report a stable `started_at` + `uptime_secs`.
/// Captured lazily on first access rather than at server-handshake time so
/// we do not require a boot hook: the gap between process start and first
/// tool call is sub-millisecond in practice.
static MCP_START: std::sync::LazyLock<chrono::DateTime<chrono::Utc>> =
    std::sync::LazyLock::new(chrono::Utc::now);

// Hard cap for in-memory read previews. Used by `validate_read_preview_target`
// which is now `#[cfg(test)]`, so this constant follows the same gating to
// keep the production lib build warning-free.
#[cfg(test)]
const MAX_READ_PREVIEW_BYTES: u64 = 1_048_576;

// `MAX_EDIT_BYTES`, `DeleteKind`, `sanitize_error`, `is_transport_error`,
// `message_implies_broken_session` and `execute_with_reset` were the
// transport-failure / pool-invalidation helpers used by the legacy per-tool
// match arms. T3 Gate 3 moved every remote tool body into
// `ai_core::remote_tools` which talks to the pool through the
// McpRemoteBackend abstraction; the pool itself owns
// invalidation today, so the helpers no longer have callers and were
// removed wholesale.

/// MCP tool definition for `tools/list`.
pub struct McpToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub category: RateCategory,
}

/// Get all 16 curated tool definitions.
pub fn tool_definitions() -> Vec<McpToolDef> {
    let mut defs = vec![
        McpToolDef {
            name: "aeroftp_mcp_info",
            description: "Return diagnostics about the running MCP process itself...",
            input_schema: json!({ "type": "object", "properties": {}, "required": [] }),
            category: RateCategory::ReadOnly,
        },
        McpToolDef {
            name: "aeroftp_profile_auth",
            description: "Authorize a saved profile headlessly. Configure client_id/client_secret/region (GitHub: mode, app_id, installation_id, pem), begin for the public authorization URL or device user code, then finish with callback_url or code+state (4shared: oauth_token+verifier). Also supports status and cancel. Tokens, PEMs, PKCE and request-token secrets remain in the encrypted vault.",
            input_schema: json!({"type":"object","properties":{
                "server":{"type":"string"},
                "request":{"type":"object","properties":{
                    "action":{"type":"string","enum":["configure","begin","finish","status","cancel"]},
                    "client_id":{"type":"string"},"client_secret":{"type":"string"},"region":{"type":"string"},
                    "mode":{"type":"string","enum":["authorize","app","pat"]},
                    "app_id":{"type":"string"},"installation_id":{"type":"string"},"pem":{"type":"string"},
                    "redirect_port":{"type":"integer","minimum":1,"maximum":65535},
                    "callback_url":{"type":"string"},"code":{"type":"string"},"state":{"type":"string"},
                    "oauth_token":{"type":"string"},"verifier":{"type":"string"}
                },"required":["action"]}
            },"required":["server","request"]}),
            category: RateCategory::Mutative,
        },
        McpToolDef {
            name: "aeroftp_close_connection",
            description: "Close a pooled server connection explicitly...",
            input_schema: json!({ "type": "object", "properties": {
                "server": { "type": "string", "description": "Server name or ID to disconnect" }
            }, "required": ["server"] }),
            category: RateCategory::Mutative,
        },
        McpToolDef {
            name: "aeroftp_check_tree",
            description: "Compare a local directory against a remote directory and report differences. The result also says how much of each tree the comparison actually covers: `local_scan_incomplete` and `remote_scan_incomplete`, with `{side}_scan_errors` (directory listings that failed), `{side}_scan_truncated` (the walk stopped at its depth or entry cap), and `{side}_policy_denied_total` (named prefixes excluded by the local-path policy). A side is reported incomplete when its counters are non-zero OR when the walk left out a path it can name, because a symbolic link is a gap without being a failure: no walk follows one, so the subtree behind it was never compared. Those paths are listed in `{side}_skipped_links` and `{side}_unseen_paths`, each capped at 1000 entries with `_total` and `_truncated` alongside, and OMITTED entirely when empty. The four counters (`{side}_scan_errors`, `{side}_policy_denied_total`) and four flags (`{side}_scan_truncated`, `{side}_scan_incomplete`) are always present, zero or false included, so an agent can branch on them without first checking whether they exist. An unnameable `policy_denied` boundary on either side returns an error instead of a partial comparison. Under summary_only=true only the counters and flags are returned, not the path lists. A file reported as missing on one side by an incomplete scan may simply be unread rather than absent: do not turn it into a delete.",
            input_schema: json!({ "type": "object", "properties": {
                "server": { "type": "string", "description": "Server name or ID" },
                "local_dir": { "type": "string", "description": "Local directory to compare" },
                "remote_dir": { "type": "string", "description": "Remote directory to compare" },
                "one_way": { "type": "boolean", "description": "Skip remote-only entries (default: false)" },
                "checksum": { "type": "boolean", "description": "Compute SHA-256 locally and request server-side checksum when supported (default: false). A file without a SHA-256 on both sides falls back to size-only comparison; `checksum_unverifiable` in the result, present when checksum=true, counts the files matched that way, whose content was not verified." },
                "exclude": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Glob patterns to exclude (e.g. '*.tmp', 'node_modules/**')"
                },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Restrict the check to this exact set of relative paths. Useful when the agent already knows the candidate set and wants to skip a full tree scan."
                },
                "max_depth": { "type": "integer", "description": "Max recursion depth (default: 100)" },
                "max_entries_reported": { "type": "integer", "description": "Cap per-group entries returned (default: 200). Used as fallback when per-group caps below are unset. Ignored when summary_only=true." },
                "max_match": { "type": "integer", "description": "Per-group cap for the `match` bucket (default: max_entries_reported). Useful set to a small number (e.g. 20) when the agent only wants a sample of matches and full visibility on diffs." },
                "max_differ": { "type": "integer", "description": "Per-group cap for the `differ` bucket (default: max_entries_reported)." },
                "max_missing_local": { "type": "integer", "description": "Per-group cap for the `missing_local` bucket (default: max_entries_reported)." },
                "max_missing_remote": { "type": "integer", "description": "Per-group cap for the `missing_remote` bucket (default: max_entries_reported)." },
                "omit_match": { "type": "boolean", "description": "Drop the `match` bucket entirely from `groups` (counter is still in `summary`). Use when the scope is dominated by matches and only diffs are actionable. Default: false." },
                "summary_only": { "type": "boolean", "description": "Return only summary counters (match/differ/missing_local/missing_remote) and has_differences. Drops the groups arrays entirely. Use for large scopes where the response would exceed MCP size limits. Default: false." },
                "group_by_depth": { "type": "integer", "description": "When > 0, add `summary.by_top_level_dir` aggregating counts grouped by the first N path segments. 1 = top-level directory only, 2 = two levels deep. Files at root are aggregated under `_root`. Default: 0 (disabled)." }
            }, "required": ["server", "local_dir", "remote_dir"] }),
            category: RateCategory::ReadOnly,
        },
        McpToolDef {
            name: "aeroftp_sync_tree",
            description: "Synchronize a local directory with a remote directory. Direction: upload, download, or both. Supports dry_run, delete_orphans (upload/download only), conflict resolution (larger/newer/skip), explicit delta_policy (disabled/size_only/mtime/hash/delta), and glob excludes. Emits progress notifications when the caller supplies a progressToken. Output shape: dry_run=true returns {plan, plan_by_op, plan_by_op_totals, plan_total, planned, scan_stats, errors}; dry_run=false returns {summary (with summary.totals), errors}. The two fields never coexist. Each plan/error entry reports the per-file `decision_policy` actually used by the core. `plan_by_op` groups the plan per operation (upload/download/delete/skip) with per-bucket caps of 250 so an agent can see every candidate of a given type even when the total plan is huge. Set summary_only=true to drop the per-entry plan/plan_by_op/errors arrays when the response would otherwise exceed MCP size limits. When at least one file traveled through the rsync delta path, `summary.delta_savings` is added with {files_using_delta, total_bytes_sent, total_size, bytes_saved, average_speedup}; the block is OMITTED entirely when no file used the delta path. `bytes_saved` can be negative when rsync overhead exceeds the savings on small-file runs. `average_speedup` is omitted when `total_bytes_sent==0`. Alongside `delta_savings`, `summary.delta_files` carries a per-file breakdown as an array of `{path, bytes_sent, total_size, speedup}`, capped at 500 entries; on runs above the cap, `summary.delta_files_truncated: true` is added and the `delta_savings` aggregate keeps counting past the cap. Both keys are OMITTED on classic-only runs. When named policy-denied prefixes are excluded, `policy_denied_total` reports their count and remains available under summary_only=true; this key is omitted when zero.",
            input_schema: json!({ "type": "object", "properties": {
                "server": { "type": "string", "description": "Server name or ID" },
                "local_dir": { "type": "string", "description": "Local root directory" },
                "remote_dir": { "type": "string", "description": "Remote root directory" },
                "direction": {
                    "type": "string",
                    "enum": ["upload", "download", "both"],
                    "description": "Direction of the sync operation"
                },
                "dry_run": { "type": "boolean", "description": "Plan only, no writes (default: false)" },
                "delete_orphans": { "type": "boolean", "description": "Delete files on the destination that no longer exist on the source. Requires direction=upload or direction=download." },
                "conflict_mode": {
                    "type": "string",
                    "enum": ["larger", "newer", "skip"],
                    "description": "How to resolve same-path size conflicts (default: larger)"
                },
                "delta_policy": {
                    "type": "string",
                    "enum": ["disabled", "size_only", "mtime", "hash", "delta"],
                    "description": "How the core decides whether a file changed before acting. Default: mtime. hash/delta also request checksums when the provider supports them."
                },
                "exclude": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Glob patterns to exclude"
                },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Restrict the sync to this exact set of relative paths (e.g. ['app/foo.ts', 'static/bar.css']). Paths are relative to local_dir/remote_dir. Maps the CLI --files-from flag: use it when the agent already knows which 15 files need syncing and wants to skip the full-tree scan cost."
                },
                "max_depth": { "type": "integer", "description": "Max recursion depth (default: 100)" },
                "summary_only": { "type": "boolean", "description": "Return only summary/planned counters and drop the per-entry plan/errors arrays. Use for large scopes where the full response would exceed MCP size limits. Default: false." }
            }, "required": ["server", "local_dir", "remote_dir", "direction"] }),
            category: RateCategory::Mutative,
        },
        // upload_many + edit live in MCP_TOOL_DEFS to keep the rich
        // descriptions / nested item-schema (no_clobber inside items[],
        // first-only flag) that downstream agents and the parity tests
        // depend on. The unified core registry has lighter shapes for
        // these tools: the dynamic injection below skips them via the
        // already-registered name (vec push order wins on `find`).
        McpToolDef {
            name: "aeroftp_upload_many",
            description: "Upload multiple local files to a remote server in a single batch. Each item may specify its own `create_parents` and `no_clobber` flags; the batch-level `no_clobber` is the default for every item that does not set it. With `delay_ms` it pauses between upload calls. Returns per-item results plus summary.totals. Serial-per-connection: one item at a time on the pooled connection, since most protocols (FTP, SFTP) do not parallelize uploads on a single session. On a provider with a native bulk upload (Proton Drive CLI mode), local files that share a remote folder go up in one native call, with the same per-item results. Set continue_on_error=false to stop at the first failure.",
            input_schema: json!({ "type": "object", "properties": {
                "server": { "type": "string", "description": "Server name or ID" },
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "local_path": { "type": "string", "description": "Local file to upload" },
                            "remote_path": { "type": "string", "description": "Destination path on the server" },
                            "create_parents": { "type": "boolean", "description": "Auto-mkdir missing parent directories (default: false)" },
                            "no_clobber": { "type": "boolean", "description": "Skip this item if the destination already exists (default: false)" }
                        },
                        "required": ["local_path", "remote_path"]
                    },
                    "description": "Items to upload (max 100)"
                },
                "continue_on_error": { "type": "boolean", "description": "Keep going after a single-item failure (default: true)" },
                "delay_ms": { "type": "integer", "description": "Pause before every upload call after the first, in milliseconds; a native bulk counts as one call (default: 0, cap: 2000)" },
                "no_clobber": { "type": "boolean", "description": "Default no_clobber for every item that does not override it (default: false)" }
            }, "required": ["server", "items"] }),
            category: RateCategory::Mutative,
        },
        McpToolDef {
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
            category: RateCategory::Mutative,
        },
        McpToolDef {
            name: "aeroftp_debug_snapshot",
            description: "Return a static diagnostic snapshot for triage: host/runtime info plus the last N redacted lines of AeroFTP.log. Sensitive data (API keys, Bearer tokens, JWTs, inline-URL passwords, emails, non-loopback IPv4, home directories, 32+ char hex blobs) is replaced with ***REDACTED*** markers before return. Read-only, no external I/O. Use to triage a user-reported issue without asking them to attach files.",
            input_schema: json!({ "type": "object", "properties": {
                "log_tail_lines": { "type": "integer", "description": "How many trailing log lines to include. Default: 200, max: 2000." }
            }, "required": [] }),
            category: RateCategory::ReadOnly,
        },
        McpToolDef {
            name: "aeroftp_debug_run_test",
            description: "Execute one self-contained diagnostic probe and return its result. Available test_id values: 'known_hosts' (parse ~/.ssh/known_hosts and count entries), 'aerovault_roundtrip' (full AeroVault v2 codec create+open in tempdir, validates the encryption stack end-to-end), 'vault_roundtrip' (credential store write+read+delete on a unique temp key, requires the user's vault to be unlocked). All probes are local, idempotent, and never overwrite the user's real data. Use to validate a specific subsystem after a suspected change.",
            input_schema: json!({ "type": "object", "properties": {
                "test_id": {
                    "type": "string",
                    "enum": ["known_hosts", "aerovault_roundtrip", "vault_roundtrip"],
                    "description": "Which probe to run"
                }
            }, "required": ["test_id"] }),
            category: RateCategory::ReadOnly,
        },
        McpToolDef {
            name: "aeroftp_benchmark",
            description: "Run the AeroFTP community benchmark suite against a saved profile and return the schema-v1 JSON report. Wraps the `aeroftp-cli benchmark` subcommand. The report is fully anonymized (no hostnames, paths, credentials, or bucket names). Use to compare a provider against the community baseline or to capture a before/after measurement after a configuration change. Long-running: 'quick' ~30s, 'standard' ~5min, 'deep' ~30min.",
            input_schema: json!({ "type": "object", "properties": {
                "profile": { "type": "string", "description": "Saved profile name to benchmark (required)" },
                "level": {
                    "type": "string",
                    "enum": ["quick", "standard", "deep", "custom"],
                    "description": "Preset level. Default: 'quick'. 'deep' may take 30+ minutes."
                },
                "sizes": { "type": "string", "description": "Override file sizes as comma-separated list. A BARE NUMBER MEANS MEBIBYTES ('1,100,1024'); K/M/G suffixes are explicit ('1M,100M,1G'). Replaces the sizes of the chosen level, at any level." },
                "runs": { "type": "integer", "description": "Override timed runs per (operation, size) tuple. Replaces the runs of the chosen level, at any level." },
                "operations": { "type": "string", "description": "Comma-separated operations subset: upload,download,latency,list,stat,delete. Replaces the operations of the chosen level, at any level." },
                "file_count": { "type": "integer", "description": "Many-small-files workload: number of files to exercise (e.g. 100, 1000). This is the workload where per-file overhead dominates. On its own it REPLACES the single-file size sweep; pass 'sizes' as well to run both axes." },
                "file_size": { "type": "string", "description": "Size of each file in the many-small-files workload. A BARE NUMBER MEANS MEBIBYTES (1 = 1 MiB); K/M/G suffixes are explicit ('64K', '4M'). Default: 64K. Total payload (file_count x file_size) is capped at 5 GiB." },
                "all_protocols": { "type": "boolean", "description": "Benchmark the profile once per transport mode of its provider instead of once overall: a Koofr account is measured over both its REST API and its WebDAV surface. Changes the RESULT SHAPE to {reports: [...], skipped: [...]}, where each report carries a 'mode' field ('api', 'webdav', 's3', 'ftp') and 'skipped' explains every mode that could not be measured (a mode with credentials of its own that the profile has none saved for, or an S3 surface needing a bucket of its own). A mode with its own credentials runs on those the profile keeps for it (the GUI's 'Remember credentials for every protocol of this account'). Without this flag the result stays a single report object. Multi-mode providers: Koofr, OpenDrive, FileLu, Filen. Default: false." },
                "anonymize_extra": { "type": "boolean", "description": "Hash the provider hint as well (extra anonymization). Default: false." }
            }, "required": ["profile"] }),
            category: RateCategory::ReadOnly,
        },
        McpToolDef {
            name: "aeroftp_transfer_stats",
            description: "Return the engine-level telemetry of the most recent DAG-engine transfer job seen by this process: byte triple (logical/wire/local-payload), retries, dispatch wait and runner nanos, concurrency high-water (slot_peak), time-to-first-byte totals, real wall-clock duration, and the process CPU/RSS/FD delta bracketing the job. Read-only, no external I/O, no arguments. Returns {available:false} when no such job has run yet. Note: this MCP server's own aeroftp_transfer / aeroftp_transfer_tree tools use the direct cross-profile path and do NOT run the DAG engine, so they are not counted here; the numbers come from GUI/CLI folder and sync transfers in the same process.",
            input_schema: json!({ "type": "object", "properties": {}, "required": [] }),
            category: RateCategory::ReadOnly,
        },
    ];

    // Inject dynamic tools from the unified core registry (T3 Gate 3).
    // Skip names that the legacy MCP_TOOL_DEFS already provides (richer
    // descriptions and nested schemas the unified registry intentionally
    // simplifies: see aeroftp_upload_many / aeroftp_edit / aeroftp_sync_tree).
    use crate::ai_core::tools::{DangerLevel, Surfaces, TOOL_DEFINITIONS};
    let already_defined: std::collections::HashSet<&'static str> =
        defs.iter().map(|d| d.name).collect();
    for core_def in TOOL_DEFINITIONS.iter() {
        if !core_def.surfaces.contains(Surfaces::MCP) {
            continue;
        }
        if already_defined.contains(core_def.name) {
            continue;
        }
        let cat = match core_def.danger {
            DangerLevel::Safe | DangerLevel::ReadOnly => RateCategory::ReadOnly,
            DangerLevel::Medium => RateCategory::Mutative,
            DangerLevel::High => RateCategory::Destructive,
        };
        defs.push(McpToolDef {
            name: core_def.name,
            description: core_def.description,
            input_schema: core_def.input_schema.clone(),
            category: cat,
        });
    }

    defs
}

// ─── Helpers ─────────────────────────────────────────────────────────

fn get_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Missing required argument: {}", key))
}

fn get_str_opt(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn get_bool_opt(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

/// Parse the optional `files` array into the `ScanOptions.files_from` set.
/// Empty or missing → `None` (no filter). Any non-string entry is skipped
/// silently: the agent will see the ones that actually matched reflected
/// in `scan_stats` / `summary`, and a typo on one entry does not kill the
/// whole tool call.
fn parse_files_from(args: &Value) -> Option<std::collections::HashSet<String>> {
    let arr = args.get("files").and_then(|v| v.as_array())?;
    if arr.is_empty() {
        return None;
    }
    let mut set = std::collections::HashSet::with_capacity(arr.len());
    for v in arr {
        if let Some(s) = v.as_str() {
            if !s.is_empty() {
                set.insert(s.to_string());
            }
        }
    }
    if set.is_empty() {
        None
    } else {
        Some(set)
    }
}

/// Gate `aeroftp_read_file` against directories and oversized files.
///
/// Only rejects files that exceed the hard in-memory cap
/// (`MAX_READ_PREVIEW_BYTES`). Files larger than the caller's `preview_bytes`
/// window but within the hard cap are accepted here and truncated downstream
/// with `truncated:true` so agents can get a tail-free preview without having
/// to retry.
///
/// Kept for the existing unit test coverage on the read-preview cap.
/// The production read path lives in `ai_core::remote_tools::read_file`
/// after T3 Gate 3: this helper is no longer wired into a tool dispatch.
#[cfg(test)]
fn validate_read_preview_target(
    is_dir: bool,
    size: u64,
    _preview_bytes: u64,
) -> Result<(), String> {
    if is_dir {
        return Err("Cannot read a directory. Use aeroftp_list_files instead.".into());
    }
    if size > MAX_READ_PREVIEW_BYTES {
        return Err(format!(
            "File too large for preview ({:.1} KB). Hard cap: {} KB. Use aeroftp_download_file for larger files.",
            size as f64 / 1024.0,
            MAX_READ_PREVIEW_BYTES / 1024,
        ));
    }
    Ok(())
}

// `parent_remote_dir`, `ensure_remote_parents`, `collapse_duplicate_ftp_code`,
// `looks_like_parent_missing_upload`, `augment_upload_error`,
// `dispatch_upload_batch`, `dispatch_delete_batch`, `UploadBatchItem`,
// DELETE_BATCH_MAX / UPLOAD_BATCH_MAX / MAX_UPLOAD_ATTEMPTS were removed
// in T3 Gate 3. Every remote tool now flows through
// `ai_core::remote_tools::dispatch_remote_tool`, which talks to the pool
// via the McpRemoteBackend abstraction and emits progress through
// EventSink. ~600 LOC of duplicated transport / error / batching logic
// gone for good.

/// Group a flat sync plan into per-operation buckets (`upload`, `download`,
/// `delete`, `skip`). Each bucket is capped at `per_op_cap` so an agent
/// inspecting one type of op gets every candidate of that type, not just
/// the early-alphabet sample that flat truncation used to return.
///
/// Returns `(by_op, truncated_flags, totals)`: three JSON objects keyed by
/// the same bucket names. `totals` reports the uncapped count per bucket so
/// the agent can tell a 300-upload plan from a 3-upload one even when both
/// come back with 250 visible entries.
fn build_plan_by_op(
    plan: &[PlanEntry],
    per_op_cap: usize,
) -> (
    serde_json::Map<String, Value>,
    serde_json::Map<String, Value>,
    serde_json::Map<String, Value>,
) {
    let mut uploads: Vec<Value> = Vec::new();
    let mut downloads: Vec<Value> = Vec::new();
    let mut deletes: Vec<Value> = Vec::new();
    let mut skips: Vec<Value> = Vec::new();
    let mut total_uploads = 0u32;
    let mut total_downloads = 0u32;
    let mut total_deletes = 0u32;
    let mut total_skips = 0u32;

    for p in plan {
        let (bucket, total) = match p.op.as_str() {
            "upload" => (&mut uploads, &mut total_uploads),
            "download" => (&mut downloads, &mut total_downloads),
            "delete_remote" | "delete_local" => (&mut deletes, &mut total_deletes),
            _ => (&mut skips, &mut total_skips),
        };
        *total += 1;
        if bucket.len() < per_op_cap {
            bucket.push(json!({
                "op": p.op,
                "path": p.path,
                "reason": p.reason,
                "bytes": p.bytes,
                "decision_policy": p.decision_policy,
            }));
        }
    }

    let mut by_op = serde_json::Map::new();
    by_op.insert("upload".to_string(), Value::Array(uploads));
    by_op.insert("download".to_string(), Value::Array(downloads));
    by_op.insert("delete".to_string(), Value::Array(deletes));
    by_op.insert("skip".to_string(), Value::Array(skips));

    let mut totals = serde_json::Map::new();
    totals.insert("upload".to_string(), json!(total_uploads));
    totals.insert("download".to_string(), json!(total_downloads));
    totals.insert("delete".to_string(), json!(total_deletes));
    totals.insert("skip".to_string(), json!(total_skips));

    let mut truncated = serde_json::Map::new();
    truncated.insert(
        "upload".to_string(),
        json!(total_uploads as usize > per_op_cap),
    );
    truncated.insert(
        "download".to_string(),
        json!(total_downloads as usize > per_op_cap),
    );
    truncated.insert(
        "delete".to_string(),
        json!(total_deletes as usize > per_op_cap),
    );
    truncated.insert("skip".to_string(), json!(total_skips as usize > per_op_cap));

    (by_op, truncated, totals)
}

/// Group the rel_path of a `DiffEntry` into a bucket key based on the first
/// `depth` path segments. `_root` is reserved for entries that have no
/// component before the last segment (e.g. `README.md`): falling through
/// to the root prevents them from colliding with a directory literally
/// named empty-string.
fn top_level_bucket(rel_path: &str, depth: usize) -> String {
    if depth == 0 {
        return "_root".to_string();
    }
    let trimmed = rel_path.trim_start_matches('/');
    let parts: Vec<&str> = trimmed.split('/').filter(|p| !p.is_empty()).collect();
    // The final segment is the file name: ignore it. Anything with no
    // parent directory is `_root`.
    if parts.len() <= 1 {
        return "_root".to_string();
    }
    let dirs_available = parts.len() - 1;
    let take = depth.min(dirs_available);
    if take == 0 {
        return "_root".to_string();
    }
    parts[..take].join("/")
}

/// Aggregate a `DiffReport` into per-bucket counters grouped by the first
/// `depth` path segments. Returned as a JSON object keyed by bucket name
/// so the agent can drill down surgically instead of running multiple
/// scoped `check_tree` calls.
fn aggregate_by_top_level(
    diff: &crate::sync_core::DiffReport,
    depth: usize,
) -> serde_json::Map<String, Value> {
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Bucket {
        match_count: u32,
        differ: u32,
        missing_local: u32,
        missing_remote: u32,
    }
    // BTreeMap for deterministic output order (alphabetical): agents do
    // structural diffs against this response and non-stable keys would
    // break caching.
    let mut buckets: BTreeMap<String, Bucket> = BTreeMap::new();
    let bump = |buckets: &mut BTreeMap<String, Bucket>,
                entry: &crate::sync_core::DiffEntry,
                pick: fn(&mut Bucket)| {
        let key = top_level_bucket(&entry.rel_path, depth);
        let b = buckets.entry(key).or_default();
        pick(b);
    };
    for e in &diff.matches {
        bump(&mut buckets, e, |b| b.match_count += 1);
    }
    for e in &diff.differ {
        bump(&mut buckets, e, |b| b.differ += 1);
    }
    for e in &diff.missing_local {
        bump(&mut buckets, e, |b| b.missing_local += 1);
    }
    for e in &diff.missing_remote {
        bump(&mut buckets, e, |b| b.missing_remote += 1);
    }
    let mut out = serde_json::Map::new();
    for (k, v) in buckets {
        out.insert(
            k,
            json!({
                "match": v.match_count,
                "differ": v.differ,
                "missing_local": v.missing_local,
                "missing_remote": v.missing_remote,
            }),
        );
    }
    out
}

/// Linux-only probe for the "executable file has been deleted since this
/// process started" condition. The kernel appends " (deleted)" to the
/// target of `/proc/self/exe` when the on-disk file no longer exists -
/// typically because the agent rebuilt the binary while an older MCP
/// process was still running. Agents that see `binary_deleted=true` know
/// the MCP they are talking to is stale and should be restarted.
///
/// Returns `None` on non-Linux (no reliable equivalent) and on read errors
/// so the response can omit the field rather than lie.
fn detect_binary_deleted() -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_link("/proc/self/exe") {
            Ok(target) => Some(target.to_string_lossy().ends_with(" (deleted)")),
            Err(_) => None,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

// ─── Pass 6: DebugPanel snapshot + test runner for MCP agents ──────────────
//
// `build_debug_snapshot` mirrors the GUI DebugPanel "Connection" + "System"
// tabs plus a redacted tail of the on-disk Rust log. Used by the
// `aeroftp_debug_snapshot` MCP tool so an agent can triage without asking
// the user to attach files.

pub(crate) async fn build_debug_snapshot(tail_n: usize) -> Value {
    let pid = std::process::id();
    let version = env!("CARGO_PKG_VERSION");
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;

    let config_dir = crate::portable::aeroftp_data_root()
        .map(|d| d.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".into());
    let vault_exists = crate::portable::aeroftp_data_root()
        .map(|d| d.join("vault.db").exists())
        .unwrap_or(false);
    let known_hosts_exists = dirs::home_dir()
        .map(|d| d.join(".ssh").join("known_hosts").exists())
        .unwrap_or(false);

    let (log_path_used, log_tail) = match crate::debug_tests::app_log_tail(tail_n).await {
        Some((path, tail)) => (Some(path.to_string_lossy().to_string()), tail),
        None => (None, String::new()),
    };

    json!({
        "pid": pid,
        "app_version": version,
        "os": os,
        "arch": arch,
        "config_dir": config_dir,
        "vault_exists": vault_exists,
        "known_hosts_exists": known_hosts_exists,
        "log_path": log_path_used,
        "log_tail_lines_requested": tail_n,
        "log_tail": log_tail,
        "redaction": "Tokens, Bearer, JWT, URL inline passwords, emails, non-loopback IPv4, home paths and 32+ hex blobs are replaced before return.",
    })
}

async fn run_debug_test_for_mcp(test_id: &str) -> Result<Value, String> {
    use std::time::Instant;
    let t0 = Instant::now();
    match test_id {
        "known_hosts" => {
            let path = match dirs::home_dir().map(|d| d.join(".ssh").join("known_hosts")) {
                Some(p) => p,
                None => {
                    return Ok(
                        json!({ "status": "warn", "duration_ms": t0.elapsed().as_millis() as u64, "message": "No home directory detected" }),
                    )
                }
            };
            if !path.exists() {
                return Ok(
                    json!({ "status": "skipped", "duration_ms": t0.elapsed().as_millis() as u64, "message": "~/.ssh/known_hosts not present" }),
                );
            }
            let content = tokio::fs::read_to_string(&path)
                .await
                .map_err(|e| e.to_string())?;
            let entries = content
                .lines()
                .filter(|l| {
                    let t = l.trim();
                    !t.is_empty() && !t.starts_with('#')
                })
                .count();
            Ok(json!({
                "status": "pass",
                "duration_ms": t0.elapsed().as_millis() as u64,
                "message": format!("known_hosts readable, {} entries", entries),
            }))
        }
        "aerovault_roundtrip" => {
            let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
            let vault_path = tmp.path().join("mcp-roundtrip.aerovault");
            let vault_str = vault_path.to_string_lossy().to_string();
            let password = "mcp-roundtrip-temp-2026".to_string();
            let opts = aerovault::CreateOptions::new(&vault_str, password.clone())
                .with_mode(aerovault::EncryptionMode::Standard);
            aerovault::Vault::create(opts).map_err(|e| format!("create: {}", e))?;
            let v = aerovault::Vault::open(&vault_str, &password)
                .map_err(|e| format!("reopen: {}", e))?;
            let entries = v.list().map_err(|e| format!("list: {}", e))?.len();
            drop(v);
            drop(tmp);
            Ok(json!({
                "status": "pass",
                "duration_ms": t0.elapsed().as_millis() as u64,
                "message": format!("AeroVault create + reopen + list OK ({} entries on fresh vault)", entries),
            }))
        }
        "vault_roundtrip" => {
            let store = match crate::credential_store::CredentialStore::from_cache() {
                Some(s) => s,
                None => {
                    return Ok(json!({
                        "status": "skipped",
                        "duration_ms": t0.elapsed().as_millis() as u64,
                        "message": "Vault locked: unlock to run this probe",
                    }))
                }
            };
            let key = format!("__aeroftp_debug_mcp_roundtrip_{}__", uuid::Uuid::new_v4());
            let value = "round_trip_test_value_OK";
            store
                .store(&key, value)
                .map_err(|e| format!("write: {}", e))?;
            let read_back = store.get(&key).map_err(|e| {
                let _ = store.delete(&key);
                format!("read: {}", e)
            })?;
            let _ = store.delete(&key);
            if read_back == value {
                Ok(json!({
                    "status": "pass",
                    "duration_ms": t0.elapsed().as_millis() as u64,
                    "message": "Vault write/read/delete cycle OK",
                }))
            } else {
                Ok(json!({
                    "status": "fail",
                    "duration_ms": t0.elapsed().as_millis() as u64,
                    "message": "Read value did not match written value",
                }))
            }
        }
        other => Err(format!(
            "Unknown test_id '{}'. Allowed: known_hosts, aerovault_roundtrip, vault_roundtrip",
            other
        )),
    }
}

// ─── Pass 7: benchmark subprocess wrap ─────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn run_benchmark_via_subprocess(
    profile: &str,
    level: &str,
    sizes: Option<&str>,
    runs: Option<u64>,
    operations: Option<&str>,
    file_count: Option<u64>,
    file_size: Option<&str>,
    all_protocols: bool,
    anonymize_extra: bool,
) -> Result<Value, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("Cannot resolve current executable: {}", e))?;

    // MCP-05: reject a `-`-leading value that argv parsing in the child would
    // mistake for a CLI flag. There is no shell here (no injection), but a crafted
    // profile/level/sizes/operations value could still flip an unintended flag.
    for (label, value) in [
        ("profile", Some(profile)),
        ("level", Some(level)),
        ("sizes", sizes),
        ("operations", operations),
        // `file_size` is user-controlled text that becomes argv exactly like
        // `sizes`, so it needs the same guard. `file_count` is an integer and
        // cannot carry a flag.
        ("file_size", file_size),
    ] {
        if let Some(v) = value {
            if v.starts_with('-') {
                return Err(format!(
                    "invalid {} value '{}': must not start with '-'",
                    label, v
                ));
            }
        }
    }

    let mut cmd = tokio::process::Command::new(&exe);
    cmd.arg("--profile")
        .arg(profile)
        .arg("--format")
        .arg("json");
    // `--quiet` keeps an ordinary run silent apart from its JSON report. A
    // fan-out run must NOT be quiet: the CLI reports the modes it could not
    // measure on stderr (they have no report to appear in), and dropping that
    // would leave the agent thinking the account only speaks the protocols it
    // sees. stdout stays pure JSON either way.
    if !all_protocols {
        cmd.arg("--quiet");
    }
    cmd.arg("benchmark").arg(level);
    if let Some(s) = sizes {
        cmd.arg("--sizes").arg(s);
    }
    if let Some(r) = runs {
        cmd.arg("--runs").arg(r.to_string());
    }
    if let Some(o) = operations {
        cmd.arg("--operations").arg(o);
    }
    if let Some(n) = file_count {
        cmd.arg("--file-count").arg(n.to_string());
    }
    if let Some(s) = file_size {
        cmd.arg("--file-size").arg(s);
    }
    if all_protocols {
        cmd.arg("--all-protocols");
    }
    if anonymize_extra {
        cmd.arg("--anonymize-extra");
    }

    let output = cmd
        .output()
        .await
        .map_err(|e| format!("Cannot spawn benchmark subprocess: {}", e))?;

    // The CLI writes the schema-v1 JSON report to stdout when invoked with
    // `--format json`. We parse and pass it through as a JSON value so the
    // agent sees structured fields instead of an opaque string. Exit 4 (a
    // measured operation failed, or some profiles of a fan-out did) and 8
    // (the profile timeout ended the run) still come with a report, whose
    // `summary.errors` say what happened: the report is the result, not an
    // error.
    let parsed = serde_json::from_slice::<Value>(&output.stdout);
    let partial = matches!(output.status.code(), Some(4) | Some(8));
    let parsed = match parsed {
        Ok(value) if output.status.success() || partial => value,
        _ if !output.status.success() => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "benchmark subprocess exited with status {}: {}",
                output.status,
                stderr.trim().chars().take(800).collect::<String>()
            ));
        }
        Err(e) => return Err(format!("Cannot parse benchmark JSON output: {}", e)),
        Ok(value) => value,
    };

    if !all_protocols {
        return Ok(parsed);
    }

    // Fan-out: the CLI emits one report per measured mode (each carrying a
    // `mode` field) and one stderr line per mode it refused to measure. The
    // agent gets both in one envelope, so "two rows" and "the other two modes
    // need their own credentials" are equally visible. The shape is stable:
    // asking for all_protocols always returns this object, even when a single
    // mode was measured.
    let reports = match parsed {
        Value::Array(items) => items,
        single => vec![single],
    };
    Ok(json!({
        "reports": reports,
        "skipped": parse_benchmark_skipped(&String::from_utf8_lossy(&output.stderr)),
    }))
}

/// Lift the fan-out's "skipped <profile> (<mode>): <reason>" diagnostics off the
/// CLI's stderr. They are the only record of a mode that produced no report, so
/// they travel in the tool result instead of being swallowed.
fn parse_benchmark_skipped(stderr: &str) -> Vec<Value> {
    stderr
        .lines()
        .filter_map(|line| line.trim().strip_prefix("skipped "))
        .filter(|rest| !rest.is_empty())
        .map(|rest| Value::String(rest.to_string()))
        .collect()
}

/// Build the payload returned by `aeroftp_mcp_info`. Kept as a standalone
/// function so unit tests can exercise the field shape without going
/// through the full tool dispatch.
fn build_mcp_info() -> Value {
    let pid = std::process::id();
    let now = chrono::Utc::now();
    let started_at = *MCP_START;
    let uptime_secs = (now - started_at).num_seconds().max(0);
    let version = env!("CARGO_PKG_VERSION");

    // Binary metadata is best-effort: if `current_exe()` or `metadata`
    // fails (e.g. restricted fs), we emit `null` for that field rather
    // than failing the whole call.
    let (binary_path, binary_mtime, binary_size) = match std::env::current_exe() {
        Ok(path) => {
            let path_str = path.to_string_lossy().into_owned();
            let (mtime, size) = match std::fs::metadata(&path) {
                Ok(meta) => {
                    let mtime_iso = meta.modified().ok().map(|t| {
                        let dt: chrono::DateTime<chrono::Utc> = t.into();
                        dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                    });
                    (mtime_iso, Some(meta.len()))
                }
                Err(_) => (None, None),
            };
            (Some(path_str), mtime, size)
        }
        Err(_) => (None, None, None),
    };

    let binary_deleted = detect_binary_deleted();

    let mut payload = json!({
        "pid": pid,
        "version": version,
        "uptime_secs": uptime_secs,
        "started_at": started_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    });
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("binary_path".to_string(), json!(binary_path));
        obj.insert("binary_mtime".to_string(), json!(binary_mtime));
        obj.insert("binary_size".to_string(), json!(binary_size));
        // Only emit `binary_deleted` on platforms where the probe is
        // meaningful. Omit on macOS/Windows so clients don't misread a
        // `null` as "definitely not deleted".
        if let Some(deleted) = binary_deleted {
            obj.insert("binary_deleted".to_string(), json!(deleted));
        }
    }
    payload
}

/// DAG-P2-07 (block E): the MCP `aeroftp_transfer_stats` accessor. Reads the
/// most recent DAG-engine job snapshot from the process-global engine-stats
/// store and renders it as a model-facing JSON payload. Split from the pure
/// [`render_transfer_stats`] renderer so unit tests can exercise the shape
/// without depending on process-global state ordering.
pub(crate) fn build_transfer_stats() -> Value {
    render_transfer_stats(crate::transfer_dag::engine_stats::latest().as_ref())
}

/// Pure renderer for the transfer-stats payload. `None` (no engine job yet)
/// renders `{available:false}` so a client never misreads an absent job as a
/// zeroed one; `Some` renders `{available:true, stats:<EngineTransferStats>}`.
fn render_transfer_stats(stats: Option<&crate::transfer_dag::EngineTransferStats>) -> Value {
    match stats {
        None => json!({ "available": false }),
        Some(s) => json!({
            "available": true,
            "stats": s,
        }),
    }
}

// `apply_replacements` and `delete_kind` were used by the legacy
// per-tool match arms removed in T3 Gate 3. The unified dispatcher
// (ai_core::remote_tools::dispatch_remote_tool) handles edits and
// deletions via the McpRemoteBackend abstraction.

/// Validate server + optional path, return error tuple if invalid.
fn validate_sp(server: &str, path: Option<&str>) -> Result<(), String> {
    security::validate_server_query(server)?;
    if let Some(p) = path {
        security::validate_remote_path(p)?;
    }
    Ok(())
}

/// Build error result.
///
/// Emits BOTH the legacy scalar `error` field (for back-compat with existing
/// consumers that read `result.error`) AND a uniform `errors` array so
/// generic reporting code can treat every tool identically: one-element
/// array on single failure, longer on aggregate failures. The element shape
/// is `{message, code?, path?}` as agreed for the uniform envelope.
fn err(msg: String) -> (Value, bool) {
    // MCP-02: every tool error is serialized into the model-facing tool result
    // (`content[0].text`). Scrub API keys / bearer tokens / x-api-key reflections
    // and the words of a refused sign-in, which can repeat the password, before
    // they reach model context, matching the AI-stream and CLI-agent paths.
    // This is the single chokepoint for all tool-result errors (the unified
    // dispatcher and every inline failure arm route through it).
    let msg = crate::ai::safe_tool_error(&msg);
    let errors = json!([{ "message": msg.clone() }]);
    (json!({ "error": msg, "errors": errors }), true)
}

/// The errors of single files in a sync, as the model reads them: the first 50,
/// scrubbed as [`err`] scrubs the error of the call.
fn sync_errors(errors: &[crate::sync::SyncError]) -> Vec<Value> {
    errors
        .iter()
        .take(50)
        .map(|e| {
            json!({
                "message": crate::ai::safe_tool_error(&e.message),
                "path": e.rel_path,
                "operation": e.operation,
                "decision_policy": e.decision_policy.as_str(),
            })
        })
        .collect()
}

/// Build success result.
fn ok(val: Value) -> (Value, bool) {
    (val, false)
}

/// Audit log and return.
fn finish(
    tool: &str,
    server: Option<&str>,
    path: Option<&str>,
    result: (Value, bool),
    start: Instant,
) -> (Value, bool) {
    let duration_ms = start.elapsed().as_millis() as u64;
    let status = if result.1 { "error" } else { "ok" };
    security::audit_log(tool, server, path, status, duration_ms);
    result
}

// ─── Execute ─────────────────────────────────────────────────────────

// `build_progress_callback` powered the legacy upload/download arms.
// Removed in T3 Gate 3: `ai_core::remote_tools` now emits progress via
// `EventSink::emit_tool_progress` directly.

/// Execute a tool call. Returns `(result_json, is_error)`.
pub async fn execute_tool(
    tool_name: &str,
    args: &Value,
    pool: &Arc<ConnectionPool>,
    rate_limiter: &security::RateLimiter,
    notifier: Option<&McpNotifier>,
) -> (Value, bool) {
    let start = Instant::now();

    // Find rate category
    let category = tool_definitions()
        .iter()
        .find(|t| t.name == tool_name)
        .map(|t| t.category)
        .unwrap_or(RateCategory::ReadOnly);

    if let Err(retry_after) = rate_limiter.check(category) {
        security::audit_log(tool_name, None, None, "rate_limited", 0);
        return err(format!(
            "Rate limit exceeded. Retry after {:.1} seconds.",
            retry_after
        ));
    }

    // T3 Gate 2 Area C: prefer the unified core dispatcher for the remote
    // tools that have been migrated. Advanced MCP-only tools still fall
    // through to the mature legacy match below; so do GUI-only core definitions
    // whose MCP implementation lives here (benchmark and transfer stats).
    {
        let ctx = crate::ai_core::mcp_impl::McpToolCtx::new(Arc::clone(pool), notifier.cloned());
        match crate::ai_core::tools::dispatch_tool(&ctx, tool_name, args).await {
            Ok(value) => return finish(tool_name, None, None, ok(value), start),
            Err(crate::ai_core::tools::ToolError::Unknown(_))
            | Err(crate::ai_core::tools::ToolError::NotMigrated(_))
            | Err(crate::ai_core::tools::ToolError::NotOnSurface { .. }) => {}
            Err(e) => return finish(tool_name, None, None, err(e.to_string()), start),
        }
    }

    match tool_name {
        "aeroftp_mcp_info" => {
            // No server/path validation: this tool has no external I/O.
            let result = ok(build_mcp_info());
            finish(tool_name, None, None, result, start)
        }
        "aeroftp_transfer_stats" => {
            // No server/path validation: reads the process-global engine-stats
            // snapshot, no external I/O.
            let result = ok(build_transfer_stats());
            finish(tool_name, None, None, result, start)
        }
        "aeroftp_debug_snapshot" => {
            let tail_n = args
                .get("log_tail_lines")
                .and_then(|v| v.as_u64())
                .unwrap_or(200)
                .min(2000) as usize;
            let snapshot = build_debug_snapshot(tail_n).await;
            finish(tool_name, None, None, ok(snapshot), start)
        }
        "aeroftp_debug_run_test" => {
            let test_id = match get_str(args, "test_id") {
                Ok(s) => s,
                Err(e) => return finish(tool_name, None, None, err(e), start),
            };
            let result = run_debug_test_for_mcp(&test_id).await;
            match result {
                Ok(v) => finish(tool_name, None, None, ok(v), start),
                Err(e) => finish(tool_name, None, None, err(e), start),
            }
        }
        "aeroftp_benchmark" => {
            let profile = match get_str(args, "profile") {
                Ok(s) => s,
                Err(e) => return finish(tool_name, None, None, err(e), start),
            };
            let level = args
                .get("level")
                .and_then(|v| v.as_str())
                .unwrap_or("quick")
                .to_string();
            let sizes = args
                .get("sizes")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let runs = args.get("runs").and_then(|v| v.as_u64());
            let operations = args
                .get("operations")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let file_count = args.get("file_count").and_then(|v| v.as_u64());
            let file_size = args
                .get("file_size")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let all_protocols = args
                .get("all_protocols")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let anonymize_extra = args
                .get("anonymize_extra")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match run_benchmark_via_subprocess(
                &profile,
                &level,
                sizes.as_deref(),
                runs,
                operations.as_deref(),
                file_count,
                file_size.as_deref(),
                all_protocols,
                anonymize_extra,
            )
            .await
            {
                Ok(v) => finish(tool_name, Some(&profile), None, ok(v), start),
                Err(e) => finish(tool_name, Some(&profile), None, err(e), start),
            }
        }
        "aeroftp_profile_auth" => {
            let server = match get_str(args, "server") {
                Ok(value) => value,
                Err(error) => return finish(tool_name, None, None, err(error), start),
            };
            let result = async {
                security::validate_server_query(&server)?;
                let store = crate::credential_store::CredentialStore::from_cache()
                    .ok_or("Vault is not open")?;
                let profiles = crate::user_partitions::mcp_list_active_server_profiles(&store)?;
                let profile = crate::mcp::pool::find_unique_profile(&profiles, &server)?;
                let user_id =
                    crate::user_partitions::cli_get_active_user(&store)?.map(|user| user.id);
                let scope = crate::profile_auth::AuthScope {
                    store: &store,
                    user_id,
                };
                let request = args.get("request").ok_or("Auth request is required")?;
                let result = crate::profile_auth::execute(&scope, profile, request).await?;
                if let Some(id) = profile.get("id").and_then(Value::as_str) {
                    pool.invalidate(id).await;
                }
                Ok::<Value, String>(result)
            }
            .await;
            match result {
                Ok(value) => finish(tool_name, Some(&server), None, ok(value), start),
                Err(error) => finish(tool_name, Some(&server), None, err(error), start),
            }
        }
        "aeroftp_close_connection" => {
            let server = match get_str(args, "server") {
                Ok(s) => s,
                Err(e) => return finish(tool_name, None, None, err(e), start),
            };
            if let Err(e) = security::validate_server_query(&server) {
                return finish(tool_name, Some(&server), None, err(e), start);
            }
            // The response distinguishes three states an agent cares about:
            //   - was_active=true,  closed=true  → there was a pooled entry
            //     and we successfully tore it down
            //   - was_active=false, closed=false → noop: nothing matched the
            //     query. This is NOT a failure, just "nothing to do"
            //   - (reserved) was_active=true,  closed=false → we matched an
            //     entry but failed to release it: currently unreachable with
            //     the fire-and-forget disconnect path, but the shape is in
            //     place for future expansion
            // `released: true` is a uniform success flag so generic reporting
            // code can check a single field ("the operation completed, no
            // agent action needed"). `closed` is kept for back-compat.
            let result = match pool.close_one(&server).await {
                Some(name) => ok(json!({
                    "server": server,
                    "closed": true,
                    "was_active": true,
                    "released": true,
                    "name": name,
                })),
                None => ok(json!({
                    "server": server,
                    "closed": false,
                    "was_active": false,
                    "released": true,
                    "reason": "no active pooled connection matched the query",
                })),
            };
            finish(tool_name, Some(&server), None, result, start)
        }
        "aeroftp_check_tree" => {
            use crate::sync_core::{
                compare_trees, scan_local_tree_checked, scan_remote_tree_checked, ScanOptions,
            };

            let server = match get_str(args, "server") {
                Ok(s) => s,
                Err(e) => return finish(tool_name, None, None, err(e), start),
            };
            let local_dir = match get_str(args, "local_dir") {
                Ok(s) => s,
                Err(e) => return finish(tool_name, Some(&server), None, err(e), start),
            };
            let remote_dir = match get_str(args, "remote_dir") {
                Ok(s) => s,
                Err(e) => {
                    return finish(tool_name, Some(&server), Some(&local_dir), err(e), start);
                }
            };
            if let Err(e) = validate_sp(&server, Some(&remote_dir)) {
                return finish(tool_name, Some(&server), Some(&remote_dir), err(e), start);
            }
            let local_access = match mcp_local_access(&local_dir) {
                Ok(scope) => scope,
                Err(e) => {
                    return finish(tool_name, Some(&server), Some(&remote_dir), err(e), start)
                }
            };
            let one_way = get_bool_opt(args, "one_way").unwrap_or(false);
            let checksum = get_bool_opt(args, "checksum").unwrap_or(false);
            let summary_only = get_bool_opt(args, "summary_only").unwrap_or(false);
            let exclude = args
                .get("exclude")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            // An invalid pattern is named here, before any scan: the scans fail
            // closed on one, but without saying which.
            if let Err(e) = crate::sync::compile_excludes(&exclude) {
                return finish(tool_name, Some(&server), Some(&remote_dir), err(e), start);
            }
            let max_depth = args
                .get("max_depth")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let cap = args
                .get("max_entries_reported")
                .and_then(|v| v.as_u64())
                .unwrap_or(200) as usize;
            // Gap 4: per-group caps. Each falls back to `cap` so existing
            // callers see no behavior change. Pass any of these to ask for a
            // tight cap on `match` (noise) while keeping `missing_remote`
            // wide for action.
            let cap_match = args
                .get("max_match")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(cap);
            let cap_differ = args
                .get("max_differ")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(cap);
            let cap_missing_local = args
                .get("max_missing_local")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(cap);
            let cap_missing_remote = args
                .get("max_missing_remote")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(cap);
            let omit_match = get_bool_opt(args, "omit_match").unwrap_or(false);
            let group_by_depth = args
                .get("group_by_depth")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(0);
            let files_from = parse_files_from(args);

            if !std::path::Path::new(&local_dir).is_dir() {
                return finish(
                    tool_name,
                    Some(&server),
                    Some(&remote_dir),
                    err(format!("Local path is not a directory: {}", local_dir)),
                    start,
                );
            }

            // When the profile carries a crypt overlay, the remote tree is
            // encrypted: decrypt it (names + rclone sizes) to match the
            // plaintext local tree, the same fix the GUI and CLI Compare carry
            // (Ehud, discussion #364). Resolve the overlay secrets before the
            // scan so server-side checksums and the flat fast-path are disabled
            // under crypt. A missing overlay password fails closed here.
            let overlay_secrets = match crate::mcp::pool::resolve_overlay_secrets(&server) {
                Ok(v) => v,
                Err(e) => {
                    return finish(tool_name, Some(&server), Some(&remote_dir), err(e), start);
                }
            };
            let crypt_active = overlay_secrets.is_some();

            // When `checksum=true`, request hashes on BOTH sides. The scan
            // silently falls back to size-only if the provider lacks server-
            // side checksum support: handled inside `scan_remote_tree`. Under a
            // crypt overlay the remote hash is over ciphertext, so it is never
            // requested.
            let opts = ScanOptions {
                local_access: Some(local_access),
                max_depth,
                exclude_patterns: exclude,
                files_from,
                compute_checksum: checksum && !crypt_active,
                compute_remote_checksum: checksum && !crypt_active,
                disable_recursive_fastpath: crypt_active,
                ..Default::default()
            };

            let result = match pool.get_provider(&server).await {
                Err(e) => err(e),
                Ok(arc) => {
                    let mut p = arc.lock().await;
                    let supports_remote_checksum = p.supports_checksum();
                    let provider_is_crypt_overlay =
                        crate::crypt_overlay_provider::is_crypt_overlay_provider(p.as_mut());
                    if crypt_active && !provider_is_crypt_overlay {
                        return finish(
                            tool_name,
                            Some(&server),
                            Some(&remote_dir),
                            err(
                                "Restricted check requires a plaintext crypt-overlay provider"
                                    .into(),
                            ),
                            start,
                        );
                    }
                    // Unlock the overlay keys (rclone-crypt from password+salt,
                    // aerocrypt by downloading the remote config) while holding
                    // the provider lock, before the remote scan. If the MCP
                    // pool has already wrapped this provider, it lists plaintext
                    // names/sizes and must not be unlocked or normalized again.
                    let crypt_keys = match &overlay_secrets {
                        Some((params, password, salt, keyfile_digest))
                            if !provider_is_crypt_overlay =>
                        {
                            match crate::crypt_compare::unlock_overlay_keys(
                                p.as_mut(),
                                params,
                                password,
                                salt,
                                keyfile_digest.as_ref(),
                            )
                            .await
                            {
                                Ok(keys) => Some(keys),
                                Err(e) => {
                                    return finish(
                                        tool_name,
                                        Some(&server),
                                        Some(&remote_dir),
                                        err(format!("Crypt overlay unlock failed: {}", e)),
                                        start,
                                    );
                                }
                            }
                        }
                        Some(_) => None,
                        None => None,
                    };
                    // The checked variants. This tool used the wrappers that
                    // drop the health of both walks, so it compared whatever it
                    // had managed to read and the agent had no way to tell:
                    // a directory that did not list, or one behind a link the
                    // walk does not follow, came back indistinguishable from a
                    // directory that is genuinely absent on the other side.
                    let (mut locals, local_scan, mut local_boundaries) =
                        scan_local_tree_checked(&local_dir, &opts);
                    let (remote_rows, remote_scan, remote_boundaries) = scan_remote_tree_checked(
                        &mut p,
                        &remote_dir,
                        &crate::crypt_compare::remote_scan_options(&opts, crypt_keys.is_some()),
                    )
                    .await;
                    // The scan already retried a transport error once. Any listing
                    // whose typed error is a dead transport sets
                    // `transport_failure`, including one that was not the first.
                    // `release_checked_session` reads that flag, not the first
                    // failure sentence. Drop the pooled session after `p` and
                    // `arc` are released, and do not scan again. NotFound, a
                    // permission error, and `timed out listing` keep the entry.
                    // No failure keeps it too.
                    let mut remotes = remote_rows;
                    if let Some(keys) = &crypt_keys {
                        // The scan read the list on ciphertext names; it is read again on
                        // the plaintext ones.
                        let scan_excludes = opts.excludes_or_everything();
                        let raw_len = remotes.len();
                        let normalized = crate::crypt_compare::normalize_remote_entries(
                            remotes,
                            keys,
                            &scan_excludes,
                        );
                        remotes = normalized.entries;
                        if keys.wrong_key_suspected(raw_len, normalized.decrypted) {
                            drop(p);
                            drop(arc);
                            release_checked_session(pool, &server, &remote_boundaries).await;
                            return finish(
                                tool_name,
                                Some(&server),
                                Some(&remote_dir),
                                err("Crypt overlay decrypted no remote entries: wrong overlay password or non-crypt remote.".to_string()),
                                start,
                            );
                        }
                    }
                    if let Err(reason) = bound_check_tree(
                        &local_dir,
                        &opts,
                        &mut locals,
                        &mut remotes,
                        &mut local_boundaries,
                        &remote_boundaries,
                    ) {
                        drop(p);
                        drop(arc);
                        release_checked_session(pool, &server, &remote_boundaries).await;
                        return finish(
                            tool_name,
                            Some(&server),
                            Some(&remote_dir),
                            err(reason),
                            start,
                        );
                    }
                    let diff = compare_trees(&locals, &remotes, one_way);
                    let mut payload = if summary_only {
                        // Skip the per-entry arrays entirely. Agents call
                        // check_tree on large scopes (thousands of files) just
                        // to get the drift counters; the arrays push the
                        // response past the MCP harness's max-tokens limit and
                        // the whole call aborts. `summary_only` keeps the
                        // useful counters and drops the noisy payload.
                        let mut summary = json!({
                            "match": diff.match_count(),
                            "differ": diff.differ_count(),
                            "missing_local": diff.missing_local_count(),
                            "missing_remote": diff.missing_remote_count(),
                        });
                        if group_by_depth > 0 {
                            if let Some(obj) = summary.as_object_mut() {
                                obj.insert(
                                    "by_top_level_dir".to_string(),
                                    Value::Object(aggregate_by_top_level(&diff, group_by_depth)),
                                );
                            }
                        }
                        let mut payload = json!({
                            "server": server,
                            "local_dir": local_dir,
                            "remote_dir": remote_dir,
                            "checksum_requested": checksum,
                            "checksum_remote_supported": supports_remote_checksum,
                            "summary_only": true,
                            "summary": summary,
                            "has_differences": diff.has_differences(),
                        });
                        // Counters only here, as `sync_tree` does: this mode
                        // exists to keep the response inside the MCP size
                        // limit, and the path lists would defeat it. The
                        // counters stay because they are what tells the agent
                        // the comparison does not cover the whole tree.
                        if let Value::Object(map) = &mut payload {
                            map.extend(check_boundaries_json(
                                (&local_scan, &local_boundaries),
                                (&remote_scan, &remote_boundaries),
                                true,
                            ));
                        }
                        payload
                    } else {
                        let entries_to_json = |entries: &[crate::sync_core::DiffEntry],
                                               group_cap: usize|
                         -> Vec<Value> {
                            entries
                                .iter()
                                .take(group_cap)
                                .map(|e| {
                                    json!({
                                        "path": e.rel_path,
                                        "local_size": e.local_size,
                                        "remote_size": e.remote_size,
                                        "local_sha256": e.local_sha256,
                                        "remote_checksum_alg": e.remote_checksum_alg,
                                        "remote_checksum_hex": e.remote_checksum_hex,
                                        "compare_method": e.compare_method,
                                    })
                                })
                                .collect()
                        };
                        let mut summary = json!({
                            "match": diff.match_count(),
                            "differ": diff.differ_count(),
                            "missing_local": diff.missing_local_count(),
                            "missing_remote": diff.missing_remote_count(),
                        });
                        if group_by_depth > 0 {
                            if let Some(obj) = summary.as_object_mut() {
                                obj.insert(
                                    "by_top_level_dir".to_string(),
                                    Value::Object(aggregate_by_top_level(&diff, group_by_depth)),
                                );
                            }
                        }
                        // Gap 4: per-group caps. `match` is the high-volume,
                        // low-action bucket (3590/4190 entries on the Aruba
                        // CMS). `omit_match` drops it entirely; otherwise the
                        // 4 bucket caps apply independently so the agent can
                        // ask for "20 sample matches but every diff" without
                        // tripping the response size cap.
                        let match_entries = if omit_match {
                            Vec::new()
                        } else {
                            entries_to_json(&diff.matches, cap_match)
                        };
                        let truncated = (!omit_match && diff.match_count() > cap_match)
                            || diff.differ_count() > cap_differ
                            || diff.missing_local_count() > cap_missing_local
                            || diff.missing_remote_count() > cap_missing_remote;
                        let mut payload = json!({
                            "server": server,
                            "local_dir": local_dir,
                            "remote_dir": remote_dir,
                            "checksum_requested": checksum,
                            "checksum_remote_supported": supports_remote_checksum,
                            "summary": summary,
                            "groups": {
                                "match": match_entries,
                                "differ": entries_to_json(&diff.differ, cap_differ),
                                "missing_local": entries_to_json(&diff.missing_local, cap_missing_local),
                                "missing_remote": entries_to_json(&diff.missing_remote, cap_missing_remote),
                            },
                            "has_differences": diff.has_differences(),
                            "truncated": truncated,
                            "omit_match": omit_match,
                        });
                        if let Value::Object(map) = &mut payload {
                            map.extend(check_boundaries_json(
                                (&local_scan, &local_boundaries),
                                (&remote_scan, &remote_boundaries),
                                false,
                            ));
                        }
                        payload
                    };
                    if checksum {
                        payload["checksum_unverifiable"] =
                            diff.checksum_unverifiable_count().into();
                    }
                    // Release the provider lock and pool Arc BEFORE invalidate
                    // so the pool sees `strong_count == 1` and actually closes
                    // the underlying socket on the detached disconnect.
                    drop(p);
                    drop(arc);
                    release_checked_session(pool, &server, &remote_boundaries).await;
                    ok(payload)
                }
            };
            finish(tool_name, Some(&server), Some(&remote_dir), result, start)
        }
        "aeroftp_sync_tree" => {
            use crate::sync_core::{
                sync_tree_core, ConflictMode, DeltaPolicy, ScanOptions, SyncDirection, SyncOptions,
            };

            let server = match get_str(args, "server") {
                Ok(s) => s,
                Err(e) => return finish(tool_name, None, None, err(e), start),
            };
            let local_dir = match get_str(args, "local_dir") {
                Ok(s) => s,
                Err(e) => return finish(tool_name, Some(&server), None, err(e), start),
            };
            let remote_dir = match get_str(args, "remote_dir") {
                Ok(s) => s,
                Err(e) => {
                    return finish(tool_name, Some(&server), Some(&local_dir), err(e), start);
                }
            };
            let direction_raw = match get_str(args, "direction") {
                Ok(s) => s,
                Err(e) => {
                    return finish(tool_name, Some(&server), Some(&remote_dir), err(e), start);
                }
            };
            let direction = match SyncDirection::parse(&direction_raw) {
                Some(d) => d,
                None => {
                    return finish(
                        tool_name,
                        Some(&server),
                        Some(&remote_dir),
                        err(format!(
                            "Invalid direction '{}': expected upload, download, or both",
                            direction_raw
                        )),
                        start,
                    );
                }
            };
            if let Err(e) = validate_sp(&server, Some(&remote_dir)) {
                return finish(tool_name, Some(&server), Some(&remote_dir), err(e), start);
            }
            let local_access = match mcp_local_access(&local_dir) {
                Ok(scope) => scope,
                Err(e) => {
                    return finish(tool_name, Some(&server), Some(&remote_dir), err(e), start)
                }
            };
            let dry_run = get_bool_opt(args, "dry_run").unwrap_or(false);
            let delete_orphans = get_bool_opt(args, "delete_orphans").unwrap_or(false);
            if delete_orphans && matches!(direction, SyncDirection::Both) {
                return finish(
                    tool_name,
                    Some(&server),
                    Some(&remote_dir),
                    err(
                        "delete_orphans is only supported with direction=upload or direction=download".into(),
                    ),
                    start,
                );
            }
            let conflict_raw = get_str_opt(args, "conflict_mode").unwrap_or_default();
            let conflict_mode = if conflict_raw.is_empty() {
                ConflictMode::Larger
            } else {
                match ConflictMode::parse(&conflict_raw) {
                    Some(c) => c,
                    None => {
                        return finish(
                            tool_name,
                            Some(&server),
                            Some(&remote_dir),
                            err(format!(
                                "Invalid conflict_mode '{}': expected larger, newer, or skip",
                                conflict_raw
                            )),
                            start,
                        );
                    }
                }
            };
            let delta_policy_raw = get_str_opt(args, "delta_policy").unwrap_or_default();
            let delta_policy = if delta_policy_raw.is_empty() {
                DeltaPolicy::default()
            } else {
                match DeltaPolicy::parse(&delta_policy_raw) {
                    Some(policy) => policy,
                    None => {
                        return finish(
                            tool_name,
                            Some(&server),
                            Some(&remote_dir),
                            err(format!(
                                "Invalid delta_policy '{}': expected disabled, size_only, mtime, hash, or delta",
                                delta_policy_raw
                            )),
                            start,
                        );
                    }
                }
            };
            let exclude = args
                .get("exclude")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            // An invalid pattern is named here, before any scan: the scans fail
            // closed on one, but without saying which.
            if let Err(e) = crate::sync::compile_excludes(&exclude) {
                return finish(tool_name, Some(&server), Some(&remote_dir), err(e), start);
            }
            let max_depth = args
                .get("max_depth")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let summary_only = get_bool_opt(args, "summary_only").unwrap_or(false);
            if !std::path::Path::new(&local_dir).is_dir() {
                return finish(
                    tool_name,
                    Some(&server),
                    Some(&remote_dir),
                    err(format!("Local path is not a directory: {}", local_dir)),
                    start,
                );
            }

            let opts = SyncOptions {
                direction,
                delta_policy,
                dry_run,
                delete_orphans,
                conflict_mode,
                scan: ScanOptions {
                    local_access: Some(local_access),
                    exclude_patterns: exclude,
                    files_from: parse_files_from(args),
                    max_depth,
                    compute_checksum: delta_policy.wants_checksums(),
                    compute_remote_checksum: delta_policy.wants_checksums(),
                    ..Default::default()
                },
                error_correction: Default::default(),
                download_segments: crate::transfer_settings::DownloadSegmentsRequest::Single {
                    reason: "MCP sync exposes no stream setting and retains its existing single-stream behavior".to_string(),
                },
                max_backlog: crate::transfer_dag::DEFAULT_ENGINE_MAX_BACKLOG,
                schedule: crate::transfer_dag::AdmissionPolicy::Fifo,
            };

            // Entry-time pool invalidate. Wave-1 added an end-of-run
            // invalidate so the NEXT tool call would start fresh; wave-2
            // stress testing showed that wasn't enough for the "preview
            // then apply" flow (sync_tree dry_run=true → sync_tree
            // dry_run=false). Even though the first run ends clean, the
            // second run's internal LIST→STOR sequence can still fail
            // with "Data connection is already open" if the underlying
            // session carries any residual state. Paying one extra
            // reconnect on every sync_tree entry guarantees the core
            // operates on a fresh control channel regardless of what
            // preceded it. See APPENDIX-08 §Gap 7 for the repro.
            let _ = pool.invalidate(&server).await;

            // The local folder as it resolves before the scan (review on
            // #1712): the preview is published under this key only, and only
            // when it still resolves there once the scan ended.
            let local_key = preview_local_key(&local_dir);
            // The preview check runs inside the pool, once it knows where the
            // connection opens and before the connection sends anything: a
            // refused apply never reaches the remote, not even through the
            // crypt overlay's unlock, which may publish a missing marker
            // (review on #1712, comment 4900143291).
            let opened = pool
                .get_provider_admitted(&server, None, |opened| {
                    sync_runs_where_previewed(&server, &local_dir, &remote_dir, dry_run, opened)
                })
                .await;
            let result = match opened {
                Err(e) => err(e),
                Ok((arc, opened)) => {
                    let mut p = arc.lock().await;
                    let stream_policy = crate::transfer_settings::resolve_download_segments(
                        &opts.download_segments,
                        Some(crate::transfer_settings::download_segments_preference_for(
                            p.provider_type(),
                        )),
                    );
                    let mut sink = NotifierSyncSink::new(notifier, dry_run);
                    sink.emit_started(&direction_raw, dry_run).await;
                    let report =
                        sync_tree_core(&mut p, &local_dir, &remote_dir, &opts, &mut sink).await;
                    sink.emit_finished(&report).await;
                    #[cfg(test)]
                    if let Some(hook) = AFTER_SYNC_FINISHED
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                    {
                        hook();
                    }
                    // Only a usable preview is recorded for an apply: a dry
                    // run whose scan failed (errors, or paths the scan could
                    // not see) leaves the previous record untouched, so an
                    // apply stays bound to the last completed preview, never
                    // to a folder no completed preview showed. The record is
                    // published after the last await of this call, below.
                    let usable_preview =
                        dry_run && report.errors.is_empty() && report.unseen_paths.is_empty();
                    // Uniform error envelope: `errors: [{message, path?, operation?}]`.
                    // Also expose a lightweight `error` scalar for back-compat with
                    // consumers that treat the old single-string shape.
                    // When summary_only=true, drop the array entirely: the
                    // `summary.errors` counter is preserved so drift counts
                    // stay visible.
                    let errors: Vec<Value> = if summary_only {
                        Vec::new()
                    } else {
                        sync_errors(&report.errors)
                    };
                    // Plan is informational and only meaningful in dry-run.
                    // `plan_cap` caps the flat array; `per_op_cap` caps each
                    // bucket of `plan_by_op`. Rationale: an agent running a
                    // sync with thousands of skip entries and a handful of
                    // real uploads can still see every upload candidate in
                    // `plan_by_op.upload`, whereas the flat `plan` truncation
                    // used to hide them all behind earlier-alphabet skips.
                    // summary_only drops both arrays while keeping totals.
                    let plan_cap = 1000usize;
                    let per_op_cap = 250usize;
                    let plan_full_len = if dry_run { sink.plan.len() } else { 0 };
                    let plan_json: Vec<Value> = if dry_run && !summary_only {
                        sink.plan
                            .iter()
                            .take(plan_cap)
                            .map(|p| {
                                json!({
                                    "op": p.op,
                                    "path": p.path,
                                    "reason": p.reason,
                                    "bytes": p.bytes,
                                    "decision_policy": p.decision_policy,
                                })
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    // Group the plan by op bucket so an agent inspecting, say,
                    // upload candidates gets them all (up to per_op_cap) even
                    // when the overall plan count is huge.
                    let (plan_by_op, plan_by_op_truncated, plan_by_op_totals) =
                        if dry_run && !summary_only {
                            build_plan_by_op(&sink.plan, per_op_cap)
                        } else {
                            (
                                serde_json::Map::new(),
                                serde_json::Map::new(),
                                serde_json::Map::new(),
                            )
                        };

                    // Split the output by mode: in dry-run there is no
                    // meaningful `summary` (no writes happened), and in a real
                    // run there is no meaningful `plan`/`planned` block. This
                    // removes the old ambiguity where both fields coexisted
                    // with contradicting counters.
                    let mut payload = if dry_run {
                        // Fold the sink plan into action counters. `reason ==
                        // "dry-run"` means the core would have acted on the
                        // file; anything else (e.g. `"identical size"`) is a
                        // genuine skip the planner would have made anyway.
                        let mut planned_uploaded = 0u32;
                        let mut planned_downloaded = 0u32;
                        let mut planned_deleted = 0u32;
                        let mut planned_skipped = 0u32;
                        for entry in &sink.plan {
                            if entry.reason == "dry-run" {
                                match entry.op.as_str() {
                                    "upload" => planned_uploaded += 1,
                                    "download" => planned_downloaded += 1,
                                    "delete_remote" | "delete_local" => planned_deleted += 1,
                                    _ => planned_skipped += 1,
                                }
                            } else {
                                planned_skipped += 1;
                            }
                        }
                        let planned_total = planned_uploaded
                            + planned_downloaded
                            + planned_deleted
                            + planned_skipped;
                        json!({
                            "server": server,
                            "local_dir": local_dir,
                            "remote_dir": remote_dir,
                            "direction": direction_raw,
                            "delta_policy": delta_policy.as_str(),
                            "modify_window": report.modify_window,
                            "dry_run": true,
                            "summary_only": summary_only,
                            "planned": {
                                "uploaded": planned_uploaded,
                                "downloaded": planned_downloaded,
                                "deleted": planned_deleted,
                                "skipped": planned_skipped,
                                "totals": {
                                    "requested": planned_total,
                                    "actionable": planned_uploaded
                                        + planned_downloaded
                                        + planned_deleted,
                                    "skipped": planned_skipped,
                                },
                            },
                            "plan": plan_json,
                            "plan_total": plan_full_len,
                            "plan_truncated": plan_full_len > plan_cap,
                            "plan_by_op": plan_by_op,
                            "plan_by_op_truncated": plan_by_op_truncated,
                            "plan_by_op_totals": plan_by_op_totals,
                            "scan_stats": {
                                "elapsed_secs": report.elapsed_secs,
                                "errors": report.error_count(),
                            },
                            "errors": errors,
                            "errors_truncated": report.error_count() > 50,
                        })
                    } else {
                        let total_processed =
                            report.uploaded + report.downloaded + report.deleted + report.skipped;
                        let total_errors = report.error_count();
                        let succeeded = report.uploaded + report.downloaded + report.deleted;
                        // Build the summary as a Map so `delta_savings` can be
                        // OMITTED (not emitted as `null`) when no file used the
                        // delta path. `serde_json::json!({…})` with an
                        // Option::None field serialises to `null`, which is
                        // noise that an MCP agent has to filter; absence is
                        // the cleaner signal.
                        let mut summary = serde_json::Map::new();
                        summary.insert("uploaded".into(), report.uploaded.into());
                        summary.insert("downloaded".into(), report.downloaded.into());
                        summary.insert("deleted".into(), report.deleted.into());
                        summary.insert("skipped".into(), report.skipped.into());
                        summary.insert("errors".into(), total_errors.into());
                        summary.insert("elapsed_secs".into(), report.elapsed_secs.into());
                        summary.insert(
                            "totals".into(),
                            json!({
                                "requested": total_processed + total_errors as u32,
                                "succeeded": succeeded,
                                "failed": total_errors as u32,
                                "skipped": report.skipped,
                                "elapsed_secs": report.elapsed_secs,
                            }),
                        );
                        if let Some(savings) = report.delta_savings.as_ref() {
                            // bytes_saved surfaced as a signed integer so
                            // rsync overhead (total_bytes_sent > total_size,
                            // rare but real on tiny files with inefficient
                            // delta) shows up as negative instead of being
                            // clipped to zero. Caller can still display
                            // max(0, bytes_saved) if desired.
                            let bytes_saved: i64 =
                                savings.total_size as i64 - savings.total_bytes_sent as i64;
                            let mut block = serde_json::Map::new();
                            block.insert(
                                "files_using_delta".into(),
                                savings.files_using_delta.into(),
                            );
                            block
                                .insert("total_bytes_sent".into(), savings.total_bytes_sent.into());
                            block.insert("total_size".into(), savings.total_size.into());
                            block.insert("bytes_saved".into(), bytes_saved.into());
                            // Omit `average_speedup` entirely when None: same
                            // absence-vs-null contract as the parent block.
                            if let Some(avg) = savings.average_speedup {
                                block.insert("average_speedup".into(), avg.into());
                            }
                            summary.insert("delta_savings".into(), Value::Object(block));
                        }
                        // PR-T03: per-file breakdown, capped at
                        // DELTA_FILES_CAP (500) so large syncs don't
                        // explode the response. Presence mirrors
                        // `delta_savings`: both driven by the same
                        // accumulator. Emit nothing when the classic
                        // path served every file, keeping the
                        // absence-vs-null contract consistent.
                        if !report.delta_files.is_empty() {
                            let files_json: Vec<Value> = report
                                .delta_files
                                .iter()
                                .map(|f| {
                                    json!({
                                        "path": f.path,
                                        "bytes_sent": f.bytes_sent,
                                        "total_size": f.total_size,
                                        "speedup": f.speedup,
                                    })
                                })
                                .collect();
                            summary.insert("delta_files".into(), Value::Array(files_json));
                            if report.delta_files_truncated {
                                summary.insert("delta_files_truncated".into(), Value::Bool(true));
                            }
                        }
                        json!({
                            "server": server,
                            "local_dir": local_dir,
                            "remote_dir": remote_dir,
                            "direction": direction_raw,
                            "delta_policy": delta_policy.as_str(),
                            "modify_window": report.modify_window,
                            "dry_run": false,
                            "summary_only": summary_only,
                            "summary": Value::Object(summary),
                            "errors": errors,
                            "errors_truncated": total_errors > 50,
                        })
                    };
                    // Additive: present only when the run left paths alone on
                    // both sides (a symbolic link it did not follow, a path its
                    // scans could not see, and everything under them), so a tree
                    // without either answers exactly as before. Under
                    // `summary_only` only the counters go out: that mode exists
                    // to keep a response inside the MCP size limit, and two
                    // lists of a thousand paths each would defeat it.
                    if let Value::Object(map) = &mut payload {
                        map.extend(sync_boundaries_json(&report, summary_only));
                        map.insert(
                            "download_segments".into(),
                            serde_json::to_value(&stream_policy)
                                .expect("stream policy is always serializable"),
                        );
                    }
                    // Release the provider lock and pool Arc BEFORE invalidate
                    // so the pool sees `strong_count == 1` and actually closes
                    // the underlying socket on the detached disconnect.
                    drop(p);
                    drop(arc);
                    // Preventive invalidate after every sync_tree run. Reason:
                    // a sync_tree (even a dry_run) issues a long chain of LIST
                    // and STOR/RETR commands that can leave the suppaftp data
                    // channel in an ambiguous state: the NEXT tool call on
                    // that pooled connection fails with "Data connection is
                    // already open" even though every intra-sync op succeeded.
                    // Cost: one reconnect per sync_tree. Acceptable given the
                    // overall duration of a sync, and it guarantees the next
                    // call (whether another sync or an upload_file) starts on
                    // a pristine control channel.
                    #[cfg(test)]
                    before_exit_invalidate(&opened.profile_id).await;
                    let _ = pool.invalidate(&server).await;
                    // The preview is published here, after the last await of
                    // the call, in the same synchronous stretch that returns
                    // the answer: the MCP wall-clock timeout drops the call at
                    // an await, so a preview the caller never receives (its
                    // final invalidate waited on the pool map past the
                    // deadline) leaves the previous record and any stale mark
                    // untouched instead of authorizing an apply on a plan
                    // nobody saw (review on #1712, comment 4893376656). A
                    // preview whose local folder moved during the scan
                    // publishes nothing; the caller is told so, and a later
                    // apply on the moved-to folder finds no record and is
                    // refused.
                    if dry_run {
                        let mut preview_published = false;
                        let mut preview_notice: Option<String> = None;
                        if usable_preview {
                            match record_sync_preview(&local_key, &local_dir, &remote_dir, &opened)
                            {
                                Ok(()) => preview_published = true,
                                Err(notice) => preview_notice = Some(notice),
                            }
                        }
                        if let Value::Object(map) = &mut payload {
                            // Whether this dry run published a preview an
                            // apply can be bound to: false when the scan was
                            // unusable or the local folder moved during it,
                            // with the reason in `preview_notice`.
                            map.insert("preview_applicable".into(), Value::Bool(preview_published));
                            if let Some(notice) = preview_notice {
                                map.insert("preview_notice".into(), notice.into());
                            }
                        }
                    }
                    ok(payload)
                }
            };
            finish(tool_name, Some(&server), Some(&remote_dir), result, start)
        }
        _ => finish(
            tool_name,
            None,
            None,
            err(format!("Unknown tool: {}", tool_name)),
            start,
        ),
    }
}

/// Most entries of each boundary list a `sync_tree` result carries.
const SYNC_BOUNDARIES_JSON_CAP: usize = 1000;

/// Drop a check_tree session whose scan leftover is a dead transport.
///
/// The caller drops the provider mutex and the pool `Arc` first. A clean
/// scan, a missing path, and a `timed out listing` sentence pass `false`
/// and leave the entry. The flag comes from the walk, so a later transport
/// failure drops the entry even when the first message is a business error.
async fn invalidate_dead_check_session(pool: &ConnectionPool, server: &str, session_dead: bool) {
    if session_dead {
        let _ = pool.invalidate(server).await;
    }
}

/// The check_tree return paths share this. The typed flag decides, so a
/// business error whose text contains a transport phrase keeps the session.
async fn release_checked_session(
    pool: &ConnectionPool,
    server: &str,
    boundaries: &crate::sync_core::ScanBoundaries,
) {
    invalidate_dead_check_session(pool, server, boundaries.transport_failure).await;
}

/// Comparison can report incomplete observations, while a policy refusal with
/// no named boundary cannot safely describe a permitted comparison scope.
fn bound_check_tree(
    local_root: &str,
    opts: &crate::sync_core::ScanOptions,
    locals: &mut Vec<crate::sync_core::LocalEntry>,
    remotes: &mut Vec<crate::sync_core::RemoteEntry>,
    local: &mut crate::sync_core::ScanBoundaries,
    remote: &crate::sync_core::ScanBoundaries,
) -> Result<(), String> {
    crate::sync_core::access::preflight(opts, locals, remotes, local);
    for (side, boundaries) in [("local", &*local), ("remote", remote)] {
        if boundaries.unbounded == Some("policy_denied") {
            return Err(crate::sync_core::scan::unbounded_refusal(
                side,
                "policy_denied",
            ));
        }
    }
    crate::sync_core::ScanBound::apply(local_root, locals, remotes, local, remote.clone());
    Ok(())
}

/// The additive keys a `sync_tree` result gains when the run left paths alone:
/// the symbolic links it did not follow and the paths its scans could not see.
/// Each list is capped, with its total and a truncation flag, and absent
/// entirely when empty, so a tree without either answers exactly as before.
///
/// With `counters_only` the lists themselves stay out and only the totals and
/// the truncation flags go out. `summary_only` passes it: that mode exists to
/// keep a response inside the MCP size limit by dropping the per-entry arrays,
/// and two boundary lists of `SYNC_BOUNDARIES_JSON_CAP` entries each would
/// defeat it. The flag still says what a full response would have cut.
/// The additive keys a `check_tree` result gains when a scan did not read its
/// whole tree: per side, whether it is incomplete, the failure counters, and
/// the paths it did not see. Each list is capped like `sync_tree`'s, carries
/// its total and a truncation flag, and is absent entirely when empty, so a
/// clean comparison answers exactly as it did before.
///
/// `{side}_scan_incomplete` is NOT `ScanCompleteness::is_complete()` alone. A
/// link is a gap with a name: no walk follows one, so the subtree behind it is
/// absent from the comparison, and it is recorded as a boundary rather than as
/// an error, which leaves the failure counters at zero. A field that asked only
/// the counters would report a complete scan in the same object that lists the
/// path it did not cover.
fn check_boundaries_json(
    local: (
        &crate::sync_core::ScanCompleteness,
        &crate::sync_core::ScanBoundaries,
    ),
    remote: (
        &crate::sync_core::ScanCompleteness,
        &crate::sync_core::ScanBoundaries,
    ),
    counters_only: bool,
) -> serde_json::Map<String, Value> {
    let mut keys = serde_json::Map::new();
    for (side, (scan, boundaries)) in [("local", local), ("remote", remote)] {
        keys.insert(
            format!("{side}_policy_denied_total"),
            boundaries
                .unseen
                .iter()
                .filter(|p| p.reason == "policy_denied")
                .count()
                .into(),
        );
        let left_out = !boundaries.links.is_empty() || !boundaries.unseen.is_empty();
        keys.insert(
            format!("{side}_scan_incomplete"),
            (!scan.is_complete() || left_out || boundaries.unbounded.is_some()).into(),
        );
        keys.insert(format!("{side}_scan_errors"), scan.list_errors.into());
        keys.insert(format!("{side}_scan_truncated"), scan.truncated.into());
        insert_capped_list(
            &mut keys,
            &format!("{side}_skipped_links"),
            &boundaries.links,
            counters_only,
        );
        insert_capped_list(
            &mut keys,
            &format!("{side}_unseen_paths"),
            &boundaries.unseen,
            counters_only,
        );
    }
    keys
}

fn sync_boundaries_json(
    report: &crate::sync_core::SyncReport,
    counters_only: bool,
) -> serde_json::Map<String, Value> {
    let mut keys = serde_json::Map::new();
    let denied = report
        .unseen_paths
        .iter()
        .filter(|p| p.reason == "policy_denied")
        .count();
    if denied > 0 {
        keys.insert("policy_denied_total".into(), denied.into());
    }
    insert_capped_list(
        &mut keys,
        "skipped_links",
        &report.skipped_links,
        counters_only,
    );
    insert_capped_list(
        &mut keys,
        "unseen_paths",
        &report.unseen_paths,
        counters_only,
    );
    insert_capped_list(
        &mut keys,
        "saved_versions_skipped",
        &report.saved_versions,
        counters_only,
    );
    keys
}

fn insert_capped_list<T: serde::Serialize>(
    keys: &mut serde_json::Map<String, Value>,
    name: &str,
    items: &[T],
    counters_only: bool,
) {
    if items.is_empty() {
        return;
    }
    if !counters_only {
        let shown = &items[..items.len().min(SYNC_BOUNDARIES_JSON_CAP)];
        keys.insert(
            name.to_string(),
            serde_json::to_value(shown).unwrap_or(Value::Null),
        );
    }
    keys.insert(format!("{name}_total"), items.len().into());
    keys.insert(
        format!("{name}_truncated"),
        (items.len() > SYNC_BOUNDARIES_JSON_CAP).into(),
    );
}

/// A single entry in the dry-run plan returned by `aeroftp_sync_tree`.
///
/// Distinct from `SyncError` in that it is informational: it describes the
/// action `sync_tree_core` would have taken. The `reason` field comes from
/// the `FileOutcome::Skipped { reason }` variant: for dry-run entries this
/// is the literal `"dry-run"`, for non-dry-run skips it is the decision
/// rationale (`"identical size"`, `"remote is larger"`, etc.).
#[derive(Debug, Clone)]
struct PlanEntry {
    op: String,
    path: String,
    reason: String,
    bytes: u64,
    decision_policy: String,
}

/// Progress sink for `aeroftp_sync_tree` that translates `SyncProgressSink`
/// events into MCP `notifications/progress` messages.
///
/// The sink keeps a running `processed` counter and a single synthetic `total`
/// of 100 so that clients that render a determinate progress bar still get
/// coherent output even when per-file byte progress is not available.
///
/// Also captures the dry-run plan: on `on_file_start` we stash the operation
/// label announced by `sync_core` and match it to the corresponding
/// `on_file_done`. This gives the agent the explicit `{op, path, reason}`
/// tuple that plain `summary.uploaded=0` could not.
struct NotifierSyncSink<'a> {
    notifier: Option<&'a McpNotifier>,
    processed: u32,
    failures: u32,
    /// Single-consumer progress drain. Constructed lazily on first use so
    /// sinks built without an active notifier pay no allocation cost.
    /// Replaces per-event `tokio::spawn`: each spawned no-op future was a
    /// task-level allocation plus scheduler entry; under a 500k-file sync
    /// those dominated the runtime.
    progress_tx: Option<mpsc::Sender<ProgressSample>>,
    /// True when `sync_tree_core` was called with `dry_run=true`. Used to
    /// short-circuit plan collection on real runs.
    dry_run: bool,
    /// Latched copy of the most recent `on_file_start` event. Cleared on
    /// the paired `on_file_done`. Since `sync_tree_core` is single-threaded
    /// per sink, there is always at most one in-flight operation.
    current_op: Option<(String, String, u64, String)>,
    /// Collected plan in emission order. Only populated when `dry_run`.
    plan: Vec<PlanEntry>,
}

impl<'a> NotifierSyncSink<'a> {
    fn new(notifier: Option<&'a McpNotifier>, dry_run: bool) -> Self {
        let progress_tx = notifier.cloned().map(|n| {
            let (tx, rx) = mpsc::channel::<ProgressSample>(64);
            spawn_progress_consumer(n, rx);
            tx
        });
        Self {
            notifier,
            processed: 0,
            failures: 0,
            progress_tx,
            dry_run,
            current_op: None,
            plan: Vec::new(),
        }
    }

    async fn emit_started(&self, direction: &str, dry_run: bool) {
        if let Some(n) = self.notifier {
            let msg = format!(
                "sync {} started{}",
                direction,
                if dry_run { " (dry run)" } else { "" }
            );
            n.send_progress(0, Some(100), Some(msg)).await;
        }
    }

    async fn emit_finished(&self, report: &crate::sync_core::SyncReport) {
        if let Some(n) = self.notifier {
            let msg = format!(
                "sync done: {} up, {} down, {} del, {} skip, {} err ({:.1}s)",
                report.uploaded,
                report.downloaded,
                report.deleted,
                report.skipped,
                report.error_count(),
                report.elapsed_secs,
            );
            n.send_progress_final(100, Some(100), Some(msg)).await;
        }
    }
}

impl crate::sync_core::SyncProgressSink for NotifierSyncSink<'_> {
    fn on_phase(&mut self, phase: crate::sync_core::SyncPhase) {
        if let Some(tx) = self.progress_tx.as_ref() {
            let label = match phase {
                crate::sync_core::SyncPhase::Scanning => "scanning",
                crate::sync_core::SyncPhase::Planning => "planning",
                crate::sync_core::SyncPhase::Executing => "executing",
                crate::sync_core::SyncPhase::Done => "done",
            };
            push_progress(tx, (0, Some(100), format!("phase: {}", label)));
        }
    }

    fn on_file_start(
        &mut self,
        rel: &str,
        total: u64,
        op: &'static str,
        decision_policy: crate::sync_core::DeltaPolicy,
    ) {
        if self.dry_run {
            self.current_op = Some((
                op.to_string(),
                rel.to_string(),
                total,
                decision_policy.as_str().to_string(),
            ));
        }
        if let Some(tx) = self.progress_tx.as_ref() {
            let msg = format!("{}: {}", op, rel);
            push_progress(tx, (self.processed.into(), None, msg));
        }
    }

    fn on_file_progress(&mut self, _rel: &str, _sent: u64, _total: u64) {
        // The sync orchestration does not (yet) propagate per-byte progress
        // from the provider callbacks. When it does, this hook is ready.
    }

    fn on_file_done(&mut self, rel: &str, outcome: &crate::sync_core::FileOutcome) {
        self.processed = self.processed.saturating_add(1);
        if matches!(outcome, crate::sync_core::FileOutcome::Failed { .. }) {
            self.failures = self.failures.saturating_add(1);
        }
        if self.dry_run {
            if let crate::sync_core::FileOutcome::Skipped { reason } = outcome {
                // Prefer the op announced via on_file_start (set for every
                // Copy decision, including dry-run upload/download/delete).
                // Without a paired start, the entry is a pre-decision skip -
                // still worth recording so the agent sees the full scan.
                let (op, bytes, decision_policy) = match self.current_op.take() {
                    Some((op, path, total, decision_policy)) if path == rel => {
                        (op, total, decision_policy)
                    }
                    Some((op, _, total, decision_policy)) => (op, total, decision_policy),
                    None => (
                        "skip".to_string(),
                        0,
                        crate::sync_core::DeltaPolicy::default()
                            .as_str()
                            .to_string(),
                    ),
                };
                self.plan.push(PlanEntry {
                    op,
                    path: rel.to_string(),
                    reason: reason.clone(),
                    bytes,
                    decision_policy,
                });
            } else {
                self.current_op = None;
            }
        }
        if let Some(tx) = self.progress_tx.as_ref() {
            let processed = self.processed;
            let failures = self.failures;
            let msg = match outcome {
                crate::sync_core::FileOutcome::Uploaded { bytes, .. } => {
                    format!("uploaded {} ({} bytes)", rel, bytes)
                }
                crate::sync_core::FileOutcome::Downloaded { bytes, .. } => {
                    format!("downloaded {} ({} bytes)", rel, bytes)
                }
                crate::sync_core::FileOutcome::Deleted { .. } => format!("deleted {}", rel),
                crate::sync_core::FileOutcome::Skipped { reason } => {
                    format!("skipped {}: {}", rel, reason)
                }
                crate::sync_core::FileOutcome::Failed { error } => {
                    format!("failed {}: {}", rel, error)
                }
            };
            let full_msg = format!(
                "{} (ok={}, err={})",
                msg,
                processed.saturating_sub(failures),
                failures
            );
            push_progress(tx, (processed.into(), None, full_msg));
        }
    }
}

/// Where each standalone `aeroftp_sync_tree` preview ran, by the sync's key
/// ([`sync_runs_where_previewed`]): the apply that follows reads it.
static SYNC_PREVIEW_STARTS: std::sync::LazyLock<std::sync::Mutex<SyncPreviewStarts>> =
    std::sync::LazyLock::new(Default::default);

/// Test barrier of [`record_sync_preview`]: runs once between the removal
/// of a stale mark and the insert of the replacement record, where an apply
/// on another thread must not find the sync unrecorded (review on #1712).
/// Armed for one profile id, so a parallel test's preview never takes it.
#[cfg(test)]
pub(crate) static BETWEEN_STALE_MARK_AND_RECORD: std::sync::Mutex<Option<ArmedBarrier>> =
    std::sync::Mutex::new(None);

/// Test signal of [`sync_runs_where_previewed`]: runs once right before the
/// check takes the preview map lock, so a test knows the check reached it
/// (review on #1712, comment 4900507431). Armed for one profile id.
#[cfg(test)]
pub(crate) static BEFORE_PREVIEW_MAP_LOCK: std::sync::Mutex<Option<ArmedBarrier>> =
    std::sync::Mutex::new(None);

/// A test barrier armed for one profile id.
#[cfg(test)]
pub(crate) type ArmedBarrier = (String, Box<dyn FnOnce() + Send>);

/// A test gate armed for one profile id: the first `Notify` is signalled when
/// the call arrives, the second releases it.
#[cfg(test)]
pub(crate) type ArmedGate = (
    String,
    std::sync::Arc<tokio::sync::Notify>,
    std::sync::Arc<tokio::sync::Notify>,
);

/// Test gate of the sync handler, right before its final pool invalidate,
/// once the scan ended: a test holds the pool map there and lets the MCP
/// timeout drop the call at that await (review on #1712, comment
/// 4893376656). Armed for one profile id.
#[cfg(test)]
pub(crate) static BEFORE_EXIT_INVALIDATE: std::sync::Mutex<Option<ArmedGate>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
async fn before_exit_invalidate(profile_id: &str) {
    let gate = {
        let mut armed = BEFORE_EXIT_INVALIDATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match armed.as_ref() {
            Some((profile, ..)) if profile == profile_id => armed.take(),
            _ => None,
        }
    };
    if let Some((_, arrived, proceed)) = gate {
        arrived.notify_one();
        proceed.notified().await;
    }
}

/// The syncs, by the local folder as the call wrote it ([`preview_request_key`])
/// rather than as it resolves, whose last preview was not applicable because
/// that folder moved during its scan. The caller reads the next apply of the
/// same arguments as the apply of that plan, wherever the path resolves by
/// then, so it is refused until a preview of those arguments completes
/// (review on #1712).
static STALE_PREVIEW_REQUESTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<(String, String, RemoteKey)>>,
> = std::sync::LazyLock::new(Default::default);

/// Test barrier of the sync handler: run once right after its final
/// notification and before the preview record is published (review on
/// #1712, I4363), where a local link can be retargeted.
#[cfg(test)]
pub(crate) static AFTER_SYNC_FINISHED: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> =
    std::sync::Mutex::new(None);

/// The start folder a preview recorded for the sync of `local_dir` (as
/// the filesystem resolves it now) and `remote_dir` on `profile_id`.
/// Only the Unix symlink test reads it: compiled with it, so a Windows test
/// build has no unused item.
#[cfg(all(test, unix))]
pub(crate) fn recorded_preview_start(
    profile_id: &str,
    local_dir: &str,
    remote_dir: &str,
) -> Option<String> {
    // Only the root is asked for by the tests that read it: its key is the
    // same whatever the provider reads paths as.
    let remote = RemoteKey::build(remote_dir, RemotePaths::Hierarchical).ok()?;
    SYNC_PREVIEW_STARTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&(profile_id.to_string(), preview_local_key(local_dir), remote))
        .filter(|record| record.applicable)
        .map(|record| record.start_folder.clone())
}

/// (resolved profile id, local folder, remote folder) to where that preview
/// ran: the start folder and the remote identity (endpoint and
/// authentication mode) of the connection that scanned it.
type SyncPreviewStarts = std::collections::HashMap<(String, String, RemoteKey), SyncPreviewWhere>;

/// Where a completed preview ran: the folder its connection opened at, on
/// which endpoint, authenticated or anonymously. An apply is bound to all
/// of it: the same folder on another endpoint, or seen anonymously, is
/// another tree whose files the preview never showed. `applicable` is false
/// for the mark a preview leaves when its local folder moved during the
/// scan: the caller was shown a plan no folder of this key matches, so the
/// apply of this sync waits for a new completed preview.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncPreviewWhere {
    start_folder: String,
    endpoint: Option<String>,
    login: crate::mcp::pool::VaultLogin,
    anonymous: bool,
    /// The destination digest of the connection that scanned
    /// ([`crate::mcp::pool::OpenedAt::destination`]).
    destination: String,
    /// The literal digest and the mode of its address
    /// ([`crate::mcp::pool::OpenedShape`]): the digest above ignores the
    /// trailing slash of a WebDAV address, which is the same resource only
    /// between two confirmed folders.
    literal_destination: String,
    served: crate::mcp::pool::Served,
    applicable: bool,
}

impl SyncPreviewWhere {
    /// The record of a preview that ran on `opened`.
    fn of(opened: &crate::mcp::pool::OpenedAt, applicable: bool) -> Self {
        Self {
            start_folder: opened.start_folder.clone(),
            endpoint: opened.endpoint.clone(),
            login: opened.login.clone(),
            anonymous: opened.anonymous,
            destination: opened.destination.clone(),
            literal_destination: opened.shape.literal_destination.clone(),
            served: opened.shape.served,
            applicable,
        }
    }
}

/// Whether a standalone `aeroftp_sync_tree` may run where its connection
/// opened (`opened`). A preview records where it ran: the folder, the
/// endpoint and the authentication mode of its connection. An apply is
/// refused, before any change, when its own connect moved the folder (the
/// Jianguoyun `dav` answer: the same `remote_dir` now names another folder
/// than when the call began), when the last preview of this sync was not
/// applicable (its local folder moved during the scan), or when the last
/// preview ran against another folder or another remote identity: an apply
/// never changes, or deletes in, a tree its preview did not show. An apply
/// of a sync never previewed runs as it always did: a preview is the
/// caller's choice, not a requirement of the tool.
fn sync_runs_where_previewed(
    server: &str,
    local_dir: &str,
    remote_dir: &str,
    dry_run: bool,
    opened: &crate::mcp::pool::OpenedAt,
) -> Result<(), String> {
    // One key per sync, however the call spelled it: the profile the server
    // name resolved to, the local folder as the filesystem resolves it and
    // the remote folder as the provider reads it ([`RemoteKey`]: an object
    // store keeps empty and `.` segments, the others drop them). A preview
    // by name and an apply by id, or `/docs/` and `/docs`, are the same sync.
    // The one constructor of that key serves the record, the lookup and the
    // stale marks, and it refuses a folder whose spelling cannot be bound.
    let remote = RemoteKey::build(remote_dir, opened.shape.paths)?;
    let key = (
        opened.profile_id.clone(),
        preview_local_key(local_dir),
        remote.clone(),
    );
    #[cfg(test)]
    {
        let mut armed = BEFORE_PREVIEW_MAP_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let hook = match armed.as_ref() {
            Some((profile, _)) if *profile == opened.profile_id => armed.take(),
            _ => None,
        };
        drop(armed);
        if let Some((_, hook)) = hook {
            hook();
        }
    }
    let previews = SYNC_PREVIEW_STARTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if dry_run {
        // A preview records where it ran only when it completes
        // (`record_sync_preview`, called by the handler after a usable dry
        // run): recording here, before the scan, would let a timed-out
        // replacement preview rebind the apply to a folder no completed
        // preview showed.
        return Ok(());
    }
    if opened.moved_by_this_connect {
        return Err(format!(
            "The server's answer moved where '{server}' opens to '{}' while this call connected, so remote_dir '{remote_dir}' names another folder than before. Nothing was synced: preview again (dry_run=true), then apply.",
            opened.start_folder
        ));
    }
    let request = (
        opened.profile_id.clone(),
        preview_request_key(local_dir),
        remote.clone(),
    );
    let stale_request = {
        let stale = STALE_PREVIEW_REQUESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A mark made while the provider read paths another way still binds
        // the folders that read as the same one now.
        stale.contains(&request)
            || stale.iter().any(|(profile, local, other)| {
                *profile == request.0 && *local == request.1 && remote.aliases_other_kind(other)
            })
    };
    if stale_request {
        return Err(format!(
            "No completed preview of this sync is on record: the last preview of '{local_dir}' ran while its local folder moved, so the plan it returned matches no folder. Nothing was synced: preview again (dry_run=true), then apply."
        ));
    }
    // A record made while the saved server read paths another way (its type
    // was edited since) is never dropped by the new spelling: `/a//b` of an
    // object store and `/a/b` of a hierarchical server may be the same
    // folder, so the apply waits for a preview of its own.
    if previews.keys().any(|(profile, local, other)| {
        *profile == key.0 && *local == key.1 && remote.aliases_other_kind(other)
    }) {
        return Err(format!(
            "The preview of this sync was made while '{server}' read remote folders as another kind of server (its type was edited since), so remote_dir '{remote_dir}' may name another folder. Nothing was synced: preview again (dry_run=true), then apply."
        ));
    }
    match previews.get(&key) {
        None => Ok(()),
        Some(previewed) if !previewed.applicable => Err(format!(
            "No completed preview of this sync is on record: the last preview of '{local_dir}' ran while its local folder moved, so the plan it returned matches no folder. Nothing was synced: preview again (dry_run=true), then apply."
        )),
        Some(previewed) if previewed.start_folder != opened.start_folder => Err(format!(
            "The preview of this sync ran with '{server}' opening at '{}', it opens at '{}' now, so remote_dir '{remote_dir}' names another folder. Nothing was synced: preview again (dry_run=true), then apply.",
            previewed.start_folder, opened.start_folder
        )),
        Some(previewed)
            if previewed.endpoint != opened.endpoint
                || previewed.login != opened.login
                || previewed.anonymous != opened.anonymous =>
        {
            // Only what changed is named, never the URL or the user: an
            // endpoint can carry a user name or a token in its query, and
            // this text reaches the MCP client (review on #1712).
            let mode = |anonymous: bool| if anonymous { "anonymous" } else { "authenticated" };
            let mut changed = Vec::new();
            if previewed.endpoint != opened.endpoint {
                changed.push("another endpoint".to_string());
            }
            if previewed.anonymous != opened.anonymous {
                changed.push(format!(
                    "{} instead of {}",
                    mode(opened.anonymous),
                    mode(previewed.anonymous)
                ));
            } else if previewed.login != opened.login {
                changed.push("another login".to_string());
            }
            Err(format!(
                "The preview of this sync ran on another remote than this connection opens ({}), so remote_dir '{remote_dir}' names another tree. Nothing was synced: preview again (dry_run=true), then apply.",
                changed.join(", ")
            ))
        }
        // Same endpoint, login and folder, another destination: a WebDAV
        // collection or an S3 bucket edited in the profile's options since
        // the preview (review on #1712, comment 4883553151). Only that it
        // changed is said: the digest stands for a URL and options.
        Some(previewed) if previewed.destination != opened.destination => Err(format!(
            "The destination of '{server}' changed since the preview of this sync ran (the collection, bucket or other location its saved options name), so remote_dir '{remote_dir}' names another tree. Nothing was synced: preview again (dry_run=true), then apply."
        )),
        // Same destination digest, but the address is another resource: a
        // file where a folder was (or the reverse), or a trailing slash
        // between addresses that were not both confirmed folders.
        Some(previewed) if !serves_the_previewed_resource(previewed, opened) => Err(format!(
            "The address '{server}' opens now serves another kind of resource than when the preview of this sync ran (a file where a folder was, or the reverse, or a spelling of the address that was not confirmed as a folder both times), so remote_dir '{remote_dir}' names another tree. Nothing was synced: preview again (dry_run=true), then apply."
        )),
        Some(_) => Ok(()),
    }
}

/// Whether the address `opened` connected to is the resource `previewed`
/// ran on, once their destination digests agree (the digest ignores the
/// trailing slash of a WebDAV address, because every directory request
/// trims it, and that holds only for a folder: a server can serve a file at
/// `/item` and a folder at `/item/`). The same spelling needs the same mode;
/// another spelling needs both to be confirmed folders. A connection that
/// has not connected yet (`Served::Unknown`) is passed: the pool admits it
/// again, with the mode, right after the connect's discovery.
fn serves_the_previewed_resource(
    previewed: &SyncPreviewWhere,
    opened: &crate::mcp::pool::OpenedAt,
) -> bool {
    use crate::mcp::pool::Served;
    match opened.shape.served {
        Served::Unknown => true,
        served if previewed.literal_destination == opened.shape.literal_destination => {
            previewed.served == served
        }
        served => previewed.served == Served::Directory && served == Served::Directory,
    }
}

/// Record where a completed dry run previewed, under the same key
/// [`sync_runs_where_previewed`] reads for the apply. Called by the sync
/// handler only after `sync_tree_core` returned a usable report (no errors,
/// nothing unseen): a timed-out or failed dry run publishes nothing and the
/// previous record stands. `scanned` is the local key resolved before the
/// scan (review on #1712): an ancestor link retargeted meanwhile would move
/// the record onto another folder's sync, whose apply would then pass its
/// check with a tree its own preview never showed. Such a preview publishes
/// no completed record and is reported to the caller as not applicable; it
/// marks the folder the path resolves to now as not applicable, so a later
/// apply there, which the caller would read as the apply of this plan, is
/// refused until a new preview completes (review on #1712). The folder it
/// scanned keeps its earlier record: the plan does describe that folder.
fn record_sync_preview(
    scanned: &str,
    local_dir: &str,
    remote_dir: &str,
    opened: &crate::mcp::pool::OpenedAt,
) -> Result<(), String> {
    let remote = RemoteKey::build(remote_dir, opened.shape.paths)?;
    if preview_local_key(local_dir) != scanned {
        let notice = format!(
            "The local folder '{local_dir}' moved during the scan, so this preview is not applicable to it and no preview was recorded for an apply: preview again (dry_run=true) on the folder as it resolves now."
        );
        tracing::info!("sync preview not recorded: its local folder moved during the scan");
        let request = (
            opened.profile_id.clone(),
            preview_request_key(local_dir),
            remote.clone(),
        );
        let key = (
            opened.profile_id.clone(),
            preview_local_key(local_dir),
            remote.clone(),
        );
        // The preview map is held across both marks, in the order the apply
        // takes the two locks, so an apply sees both or neither.
        let mut previews = SYNC_PREVIEW_STARTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stale = STALE_PREVIEW_REQUESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The marks of this folder under another reading of paths are
        // replaced by this one: kept, they would refuse its apply for good.
        stale.retain(|(profile, local, other)| {
            !(*profile == request.0 && *local == request.1 && remote.aliases_other_kind(other))
        });
        stale.insert(request);
        previews.retain(|(profile, local, other), _| {
            !(*profile == key.0 && *local == key.1 && remote.aliases_other_kind(other))
        });
        previews.insert(key, SyncPreviewWhere::of(opened, false));
        return Err(notice);
    }
    let key = (
        opened.profile_id.clone(),
        scanned.to_string(),
        remote.clone(),
    );
    let request = (
        opened.profile_id.clone(),
        preview_request_key(local_dir),
        remote.clone(),
    );
    // A completed preview of these arguments replaces a stale one. The
    // preview map is held across the removal of the stale mark and the
    // insert of the record, in the order the apply takes the two locks: an
    // apply sees the mark or the record, never neither (review on #1712).
    let mut previews = SYNC_PREVIEW_STARTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    {
        let mut stale = STALE_PREVIEW_REQUESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stale.remove(&request);
        stale.retain(|(profile, local, other)| {
            !(*profile == request.0 && *local == request.1 && remote.aliases_other_kind(other))
        });
    }
    #[cfg(test)]
    {
        let mut armed = BETWEEN_STALE_MARK_AND_RECORD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let hook = match armed.as_ref() {
            Some((profile, _)) if *profile == opened.profile_id => armed.take(),
            _ => None,
        };
        drop(armed);
        if let Some((_, hook)) = hook {
            hook();
        }
    }
    // Records of this folder under another reading of paths (the saved
    // server changed type) are superseded by the one just made.
    previews.retain(|(profile, local, other), _| {
        !(*profile == key.0 && *local == key.1 && remote.aliases_other_kind(other))
    });
    previews.insert(key, SyncPreviewWhere::of(opened, true));
    Ok(())
}

/// [`record_sync_preview`] for the pool's handler tests, which publish a
/// replacement preview while an apply runs through the handler, and for
/// the preview tests that run on every platform.
#[cfg(test)]
pub(crate) fn record_sync_preview_in_test(
    scanned: &str,
    local_dir: &str,
    remote_dir: &str,
    opened: &crate::mcp::pool::OpenedAt,
) -> Result<(), String> {
    record_sync_preview(scanned, local_dir, remote_dir, opened)
}

/// [`sync_runs_where_previewed`] for the pool's tests, which hand it to
/// [`crate::mcp::pool::ConnectionPool::get_provider_admitted`] as the sync
/// handler does, on a pooled connection the handler's own entry-time
/// invalidate would otherwise always drop.
#[cfg(test)]
pub(crate) fn sync_runs_where_previewed_in_test(
    server: &str,
    local_dir: &str,
    remote_dir: &str,
    dry_run: bool,
    opened: &crate::mcp::pool::OpenedAt,
) -> Result<(), String> {
    sync_runs_where_previewed(server, local_dir, remote_dir, dry_run, opened)
}

/// [`preview_local_key`] for the same tests.
#[cfg(test)]
pub(crate) fn preview_local_key_in_test(local_dir: &str) -> String {
    preview_local_key(local_dir)
}

/// The local folder of a sync as the filesystem resolves it (symlinks,
/// `..`, a trailing separator), or as written when it cannot be resolved.
fn preview_local_key(local_dir: &str) -> String {
    std::fs::canonicalize(local_dir)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| local_dir.to_string())
}

/// The local folder of a sync as the call wrote it, made absolute without
/// following any link and without its trailing separators: the arguments a
/// caller repeats, whatever they resolve to at the time.
fn preview_request_key(local_dir: &str) -> String {
    let absolute = std::path::absolute(local_dir)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| local_dir.to_string());
    let trimmed = absolute.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        absolute
    } else {
        trimmed.to_string()
    }
}

use crate::ai_core::credential_provider::RemotePaths;

/// One remote folder of a sync, spelled the way its provider reads paths
/// (review on #1712, thread 4905323491, round 2). The one constructor
/// ([`Self::build`]) serves the record, the lookup and the stale marks.
///
/// - An object store ([`RemotePaths::ObjectStore`], S3 `prefix_of`) lists
///   `a//b/`, `a/./b/` and `a/b/` as three prefixes: only the edge slashes go.
/// - A hierarchical provider ([`RemotePaths::Hierarchical`]) resolves empty
///   and `.` segments, as the server or the URL does: `/docs/`, `docs`,
///   `//docs` and `/./docs` are one folder, and so is `/a//b` with `/a/b`.
/// - A provider not established either way ([`RemotePaths::Unclassified`])
///   is refused a folder with such a segment, so no alias can slip past its
///   record.
///
/// `.` alone is the folder itself. `..` is refused before this by
/// `security::validate_remote_path`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RemoteKey {
    paths: RemotePaths,
    key: String,
}

impl RemoteKey {
    fn build(remote_dir: &str, paths: RemotePaths) -> Result<Self, String> {
        let trimmed = remote_dir.trim_matches('/');
        let literal = if trimmed.is_empty() || trimmed == "." {
            "/".to_string()
        } else {
            format!("/{trimmed}")
        };
        let key = match paths {
            RemotePaths::ObjectStore => literal,
            RemotePaths::Hierarchical => alias_form(&literal),
            RemotePaths::Unclassified => {
                let plain = alias_form(&literal);
                if plain != literal {
                    return Err(format!(
                        "The remote folder '{remote_dir}' holds an empty or '.' segment, which this server may or may not read as the plain folder, so a sync of it cannot be bound to its preview. Nothing was synced: write the folder without them (for example '{plain}')."
                    ));
                }
                plain
            }
        };
        Ok(Self { paths, key })
    }

    /// Whether `other`, recorded under another reading of paths, may name
    /// the folder this key names: the two agree once empty and `.` segments
    /// are dropped.
    fn aliases_other_kind(&self, other: &Self) -> bool {
        self.paths != other.paths && alias_form(&self.key) == alias_form(&other.key)
    }
}

/// A remote path with its empty and `.` segments dropped.
fn alias_form(path: &str) -> String {
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    format!("/{}", segments.join("/"))
}

/// Shared by check_tree and sync_tree; clients cannot turn off the policy.
fn mcp_local_access(
    root: &str,
) -> Result<std::sync::Arc<crate::sync_core::access::LocalAccessScope>, String> {
    security::validate_remote_path(root)?;
    mcp_local_access_with_policy(root, security::McpLocalPathPolicy::capture()?)
}

fn mcp_local_access_with_policy(
    root: &str,
    policy: security::McpLocalPathPolicy,
) -> Result<std::sync::Arc<crate::sync_core::access::LocalAccessScope>, String> {
    security::validate_remote_path(root)?;
    Ok(std::sync::Arc::new(
        crate::sync_core::access::LocalAccessScope::new(
            std::path::Path::new(root),
            std::sync::Arc::new(policy),
        )?,
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        parse_benchmark_skipped, tool_definitions, validate_read_preview_target,
        MAX_READ_PREVIEW_BYTES,
    };

    /// A standalone sync apply with no preview recorded is still refused when
    /// its own connect moved where the server opens: `remote_dir` then names
    /// another folder than when the call began. An apply whose connect moved
    /// nothing runs as it always did (a preview is the caller's choice), an
    /// apply where a completed preview ran runs, and a preview always runs.
    #[test]
    fn a_sync_apply_whose_connect_moved_the_folder_is_refused_without_a_preview() {
        use crate::mcp::pool::OpenedAt;
        let at = |folder: &str, moved: bool| OpenedAt {
            shape: Default::default(),
            profile_id: "srv_never".to_string(),
            start_folder: folder.to_string(),
            moved_by_this_connect: moved,
            endpoint: Some("https://dav.example.test/dav".to_string()),
            login: crate::mcp::pool::VaultLogin::default(),
            anonymous: false,
            destination: String::new(),
        };
        let check = |dry_run, opened: &OpenedAt| {
            super::sync_runs_where_previewed("never-previewed", "/l", "/", dry_run, opened)
        };
        assert_eq!(check(false, &at("/dav/", false)), Ok(()));
        let refused = check(false, &at("/dav/", true)).unwrap_err();
        assert!(refused.contains("while this call connected"), "{refused}");
        // A completed preview records where it ran; the apply there runs.
        super::record_sync_preview("/l", "/l", "/", &at("/", false)).unwrap();
        assert_eq!(check(false, &at("/", false)), Ok(()));
        assert_eq!(
            super::sync_runs_where_previewed("moved-preview", "/l", "/", true, &at("/dav/", true)),
            Ok(()),
            "a preview shows the moved folder itself"
        );
    }

    /// The preview record is bound to the remote identity of the preview's
    /// connection, not only to its start folder: an authenticated preview at
    /// `/` is not an anonymous view of `/`, and another endpoint's `/` is
    /// another tree (review on #1712, comment 4899232727). The unchanged
    /// identity still applies.
    #[test]
    fn a_sync_apply_is_bound_to_the_previews_endpoint_and_auth_mode() {
        use crate::mcp::pool::OpenedAt;
        let local = tempfile::tempdir().unwrap();
        let local_dir = local.path().to_string_lossy().into_owned();
        let at_as = |folder: &str, endpoint: Option<&str>, login: &str, anonymous: bool| OpenedAt {
            shape: Default::default(),
            profile_id: "srv_identity".to_string(),
            start_folder: folder.to_string(),
            moved_by_this_connect: false,
            endpoint: endpoint.map(str::to_string),
            login: crate::mcp::pool::VaultLogin(Some(login.to_string())),
            anonymous,
            destination: String::new(),
        };
        let at = |folder: &str, endpoint: Option<&str>, anonymous: bool| {
            at_as(folder, endpoint, "alice-sentinel-login", anonymous)
        };
        // Both endpoints carry a token in their query: no refusal may spell
        // either, nor a login (review on #1712).
        let endpoint = "https://dav.example.test/dav?token=old-sentinel-value";
        super::record_sync_preview(
            &super::preview_local_key(&local_dir),
            &local_dir,
            "/",
            &at("/", Some(endpoint), false),
        )
        .unwrap();
        assert_eq!(
            super::sync_runs_where_previewed(
                "srv_identity",
                &local_dir,
                "/",
                false,
                &at("/", Some(endpoint), false)
            ),
            Ok(()),
            "the unchanged identity still applies"
        );
        for (opened, named) in [
            (
                at("/", Some(endpoint), true),
                "anonymous instead of authenticated",
            ),
            (
                at(
                    "/",
                    Some("https://other.example.test/dav?token=new-sentinel-value"),
                    false,
                ),
                "another endpoint",
            ),
            (at("/", None, false), "another endpoint"),
            // Another account on the same endpoint at the same folder.
            (
                at_as("/", Some(endpoint), "bob-sentinel-login", false),
                "another login",
            ),
        ] {
            let refused =
                super::sync_runs_where_previewed("srv_identity", &local_dir, "/", false, &opened)
                    .unwrap_err();
            assert!(
                refused.contains("another tree")
                    && refused.contains("preview again")
                    && refused.contains(named),
                "{refused}"
            );
            for secret in ["sentinel-value", "sentinel-login", "dav.example.test"] {
                assert!(!refused.contains(secret), "{secret} in {refused}");
            }
        }
    }

    /// Review on #1712 (comment 4883553151): an apply is bound to the
    /// destination its preview's connection was built for, beside the
    /// folder, endpoint and login. The digest is
    /// `connection_destination` of the config the provider is built with:
    /// a WebDAV collection the builder splices from `options.basePath`, the
    /// `{username}` template and the port all move it, a base the builder
    /// ignores (the host carries its own path) does not; for S3 the bucket
    /// does. The refusal names none of those values.
    #[test]
    fn a_sync_apply_is_bound_to_the_previews_destination() {
        use crate::ai_core::credential_provider::connection_destination;
        use crate::mcp::pool::OpenedAt;
        use crate::providers::{ProviderConfig, ProviderType};
        let destination = |protocol: &str, host: &str, user: &str, options: serde_json::Value| {
            let profile = serde_json::json!({
                "protocol": protocol, "host": host, "username": user, "options": options,
            });
            let mut extra = std::collections::HashMap::new();
            crate::profile_loader::apply_profile_options(&mut extra, &profile);
            let provider_type = if protocol == "s3" {
                ProviderType::S3
            } else {
                ProviderType::WebDav
            };
            connection_destination(
                &profile,
                &ProviderConfig {
                    name: "destination".to_string(),
                    provider_type,
                    host: host.to_string(),
                    port: None,
                    username: Some(user.to_string()),
                    password: None,
                    initial_path: Some("/".to_string()),
                    extra,
                },
            )
        };
        let dav = |host: &str, user: &str, base: &str| {
            destination("webdav", host, user, serde_json::json!({"basePath": base}))
        };
        let s3 = |bucket: &str| {
            destination(
                "s3",
                "https://s3.example.test",
                "key",
                serde_json::json!({"bucket": bucket, "region": "eu-1"}),
            )
        };
        let host = "https://dav.example.test";
        // Moved: another base on a host without a path, another bucket,
        // another expanded user, another port.
        assert_ne!(dav(host, "alice", "/team-a"), dav(host, "alice", "/team-b"));
        assert_ne!(s3("bucket-a-sentinel"), s3("bucket-b-sentinel"));
        let template = "https://dav.example.test/{username}";
        assert_ne!(dav(template, "alice", ""), dav(template, "bob", ""));
        assert_ne!(
            dav(host, "alice", "/team-a"),
            dav("https://dav.example.test:8443", "alice", "/team-a")
        );
        // Not moved: the same values, a base the host's own path overrides,
        // and a base written into the host instead of the options.
        assert_eq!(dav(host, "alice", "/team-a"), dav(host, "alice", "/team-a"));
        assert_eq!(s3("bucket-a-sentinel"), s3("bucket-a-sentinel"));
        let own = "https://dav.example.test/team-a";
        assert_eq!(dav(own, "alice", "/team-a"), dav(own, "alice", "/team-b"));
        assert_eq!(dav(own, "alice", ""), dav(host, "alice", "/team-a"));
        assert_ne!(dav(host, "alice", ""), dav(host, "alice", "/team-a"));

        let local = tempfile::tempdir().unwrap();
        let local_dir = local.path().to_string_lossy().into_owned();
        let at = |destination: String| OpenedAt {
            shape: Default::default(),
            profile_id: "srv_destination".to_string(),
            start_folder: "/".to_string(),
            moved_by_this_connect: false,
            endpoint: Some("https://s3.example.test".to_string()),
            login: crate::mcp::pool::VaultLogin(Some("key".to_string())),
            anonymous: false,
            destination,
        };
        for (previewed, applied) in [
            (s3("bucket-a-sentinel"), s3("bucket-b-sentinel")),
            (dav(host, "alice", "/team-a"), dav(host, "alice", "/team-b")),
        ] {
            super::record_sync_preview(
                &super::preview_local_key(&local_dir),
                &local_dir,
                "/",
                &at(previewed.clone()),
            )
            .unwrap();
            assert_eq!(
                super::sync_runs_where_previewed(
                    "srv_destination",
                    &local_dir,
                    "/",
                    false,
                    &at(previewed.clone())
                ),
                Ok(()),
                "the unchanged destination still applies"
            );
            let refused = super::sync_runs_where_previewed(
                "srv_destination",
                &local_dir,
                "/",
                false,
                &at(applied.clone()),
            )
            .unwrap_err();
            assert!(
                refused.contains("destination of 'srv_destination' changed since the preview")
                    && refused.contains("preview again"),
                "{refused}"
            );
            for secret in [
                "sentinel",
                "team-",
                "example.test",
                previewed.as_str(),
                applied.as_str(),
            ] {
                assert!(!refused.contains(secret), "{secret} in {refused}");
            }
            // A dry run is never refused: it is how the new preview is made.
            assert_eq!(
                super::sync_runs_where_previewed(
                    "srv_destination",
                    &local_dir,
                    "/",
                    true,
                    &at(applied)
                ),
                Ok(())
            );
        }
    }

    /// Review on #1712 (I4363): a preview publishes under the local folder
    /// it resolved before its scan. B/child holds a preview made at `/`. A
    /// preview of L/child, which resolved to A/child at `/dav/`, sees the
    /// link L retargeted to B before it publishes: it records nothing, so
    /// an apply of B/child at `/dav/` is still refused by B/child's own
    /// record, and A/child gets no record its scan did not end in.
    #[cfg(unix)]
    #[test]
    fn a_preview_whose_local_folder_moved_during_the_scan_publishes_nothing() {
        use crate::mcp::pool::OpenedAt;
        let root = tempfile::tempdir().unwrap();
        for side in ["A/child", "B/child"] {
            std::fs::create_dir_all(root.path().join(side)).unwrap();
        }
        let link = root.path().join("L");
        std::os::unix::fs::symlink(root.path().join("A"), &link).unwrap();
        let through_link = link.join("child").to_string_lossy().into_owned();
        let b_child = root.path().join("B/child").to_string_lossy().into_owned();
        let at = |folder: &str| OpenedAt {
            shape: Default::default(),
            profile_id: "srv_link".to_string(),
            start_folder: folder.to_string(),
            moved_by_this_connect: false,
            endpoint: Some("https://dav.example.test/dav".to_string()),
            login: crate::mcp::pool::VaultLogin::default(),
            anonymous: false,
            destination: String::new(),
        };
        super::record_sync_preview(&super::preview_local_key(&b_child), &b_child, "/", &at("/"))
            .unwrap();

        // The preview of L/child resolved before its scan: A/child.
        let scanned = super::preview_local_key(&through_link);
        assert!(scanned.ends_with("A/child"), "{scanned}");
        // L is retargeted to B during the final notification.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(root.path().join("B"), &link).unwrap();
        let notice =
            super::record_sync_preview(&scanned, &through_link, "/", &at("/dav/")).unwrap_err();
        assert!(notice.contains("not applicable"), "{notice}");

        // The folder the path resolves to now is marked not applicable: its
        // apply would be read as the apply of the plan just returned, which
        // describes another folder, so it waits for a new completed preview,
        // wherever it connects. Its earlier completed record is replaced.
        for start in ["/dav/", "/"] {
            let refused =
                super::sync_runs_where_previewed("srv_link", &b_child, "/", false, &at(start))
                    .unwrap_err();
            assert!(
                refused.contains("No completed preview") && refused.contains("preview again"),
                "B/child at {start}: {refused}"
            );
        }
        // The folder it scanned gets no record from it.
        let a_child = root.path().join("A/child").to_string_lossy().into_owned();
        assert!(super::SYNC_PREVIEW_STARTS
            .lock()
            .unwrap()
            .get(&(
                "srv_link".to_string(),
                super::preview_local_key(&a_child),
                super::RemoteKey::build(
                    "/",
                    crate::ai_core::credential_provider::RemotePaths::Hierarchical
                )
                .unwrap()
            ))
            .is_none());
        // The same arguments keep the refusal wherever the path resolves
        // next: L back to A, or on to C, neither previewed before. The
        // caller would read that apply as the apply of the plan it got.
        std::fs::create_dir_all(root.path().join("C/child")).unwrap();
        for target in ["A", "C"] {
            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(root.path().join(target), &link).unwrap();
            let refused = super::sync_runs_where_previewed(
                "srv_link",
                &through_link,
                "/",
                false,
                &at("/dav/"),
            )
            .unwrap_err();
            assert!(
                refused.contains("No completed preview") && refused.contains("preview again"),
                "L -> {target}: {refused}"
            );
        }
        // An independent sync is untouched: A/child by its own path was
        // never previewed and applies as before.
        assert_eq!(
            super::sync_runs_where_previewed("srv_link", &a_child, "/", false, &at("/dav/")),
            Ok(())
        );
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(root.path().join("B"), &link).unwrap();
        // Control: a link left alone publishes under the folder it scanned,
        // and that completed preview lifts the refusal of its arguments.
        let scanned = super::preview_local_key(&through_link);
        super::record_sync_preview(&scanned, &through_link, "/", &at("/dav/")).unwrap();
        assert_eq!(
            super::sync_runs_where_previewed("srv_link", &b_child, "/", false, &at("/dav/")),
            Ok(())
        );
        assert_eq!(
            super::sync_runs_where_previewed("srv_link", &through_link, "/", false, &at("/dav/")),
            Ok(())
        );

        // The replacement of a stale preview publishes atomically, its apply
        // through the handler arriving at the preview map lock meanwhile:
        // `mcp::pool::tests::an_apply_during_a_replacement_publication_waits_for_its_record`.
    }

    /// Round 2 of review on #1712 (thread 4905323491): the key of a remote
    /// folder follows how its provider reads paths. An object store keeps
    /// empty and `.` segments (`a//b/` and `a/b/` are two prefixes), a
    /// hierarchical provider drops them, and one not established either way
    /// refuses a folder that holds them. Every spelling of the root is the
    /// root, and the edge slashes never count.
    #[test]
    fn a_remote_folder_key_follows_how_the_provider_reads_paths() {
        use crate::ai_core::credential_provider::RemotePaths::{
            self, Hierarchical, ObjectStore, Unclassified,
        };
        let key = |dir: &str, paths| super::RemoteKey::build(dir, paths).map(|key| key.key);
        // Object store: only the edge slashes go.
        assert_eq!(key("/a//b", ObjectStore).unwrap(), "/a//b");
        assert_eq!(key("/a/./b/", ObjectStore).unwrap(), "/a/./b");
        assert_ne!(key("/a//b", ObjectStore), key("/a/b", ObjectStore));
        assert_ne!(key("/a/./b", ObjectStore), key("/a/b", ObjectStore));
        assert_eq!(key("/a/b/", ObjectStore), key("a/b", ObjectStore));
        // Hierarchical: every spelling of one folder is one key.
        for spelled in ["/a/b", "a/b/", "//a//b", "/a/./b", "./a/b/.", "/a//b/"] {
            assert_eq!(key(spelled, Hierarchical).unwrap(), "/a/b", "{spelled}");
        }
        // The root, in every provider.
        for root in ["", "/", "//", ".", "./"] {
            for paths in [ObjectStore, Hierarchical, Unclassified] {
                assert_eq!(key(root, paths).unwrap(), "/", "{root:?} {paths:?}");
            }
        }
        // Not established: the plain folder is bound, an alias is refused.
        assert_eq!(key("/a/b/", Unclassified).unwrap(), "/a/b");
        for ambiguous in ["/a//b", "/a/./b", "./a", "a/."] {
            let refused = key(ambiguous, Unclassified).unwrap_err();
            assert!(
                refused.contains("Nothing was synced") && refused.contains("without them"),
                "{ambiguous}: {refused}"
            );
        }
        // The provider type decides, never a folder name.
        use crate::providers::ProviderType as P;
        for object_store in [P::S3, P::Azure, P::Swift] {
            assert_eq!(RemotePaths::of(object_store), ObjectStore, "{object_store}");
        }
        for resolving in [P::Ftp, P::Sftp, P::WebDav, P::Local, P::Cloudinary] {
            assert_eq!(RemotePaths::of(resolving), Hierarchical, "{resolving}");
        }
        for unknown in [P::Dropbox, P::GoogleDrive, P::Backblaze, P::Box, P::GitHub] {
            assert_eq!(RemotePaths::of(unknown), Unclassified, "{unknown}");
        }
    }

    /// An `OpenedAt` for the preview tests below: one profile, the folder
    /// `/`, the destination digest and shape given.
    fn opened_shaped(
        profile: &str,
        destination: &str,
        paths: crate::ai_core::credential_provider::RemotePaths,
        literal: &str,
        served: crate::mcp::pool::Served,
    ) -> crate::mcp::pool::OpenedAt {
        crate::mcp::pool::OpenedAt {
            profile_id: profile.to_string(),
            start_folder: "/".to_string(),
            moved_by_this_connect: false,
            endpoint: Some("https://dav.example.test".to_string()),
            login: crate::mcp::pool::VaultLogin::default(),
            anonymous: false,
            destination: destination.to_string(),
            shape: crate::mcp::pool::OpenedShape {
                paths,
                served,
                literal_destination: literal.to_string(),
            },
        }
    }

    /// Round 2 of review on #1712 (thread 4905323491): one WebDAV preview of
    /// `/a/b` on collection A binds the apply of every spelling of that
    /// folder, so `/a/./b` after the collection was edited to B is refused
    /// (before, its own key found no record and the apply ran); an unchanged
    /// destination still applies. On an object store the dot and the empty
    /// segment are other prefixes, each with its own record.
    #[test]
    fn a_webdav_preview_binds_every_spelling_of_its_folder_and_s3_keeps_prefixes_apart() {
        use crate::ai_core::credential_provider::RemotePaths::{Hierarchical, ObjectStore};
        use crate::mcp::pool::Served::Directory;
        let local = tempfile::tempdir().unwrap();
        let local_dir = local.path().to_string_lossy().into_owned();
        let scanned = super::preview_local_key(&local_dir);
        let apply = |profile: &str, remote_dir: &str, paths, destination: &str| {
            super::sync_runs_where_previewed(
                profile,
                &local_dir,
                remote_dir,
                false,
                &opened_shaped(profile, destination, paths, "", Directory),
            )
        };

        super::record_sync_preview(
            &scanned,
            &local_dir,
            "/a/b",
            &opened_shaped("srv_alias_dav", "collection-a", Hierarchical, "", Directory),
        )
        .unwrap();
        for spelled in ["/a/./b", "/a//b", "a/b/", "/a/b/.", "//a/b"] {
            let refused =
                apply("srv_alias_dav", spelled, Hierarchical, "collection-b").unwrap_err();
            assert!(
                refused.contains("changed since the preview"),
                "{spelled}: {refused}"
            );
            assert_eq!(
                apply("srv_alias_dav", spelled, Hierarchical, "collection-a"),
                Ok(()),
                "the unchanged destination applies on {spelled}"
            );
        }

        // S3: a prefix with a dot and one without are two syncs.
        for (remote_dir, bucket) in [
            ("/a/./b", "bucket-a"),
            ("/a//b", "bucket-b"),
            ("/a/b", "bucket-c"),
        ] {
            super::record_sync_preview(
                &scanned,
                &local_dir,
                remote_dir,
                &opened_shaped("srv_alias_s3", bucket, ObjectStore, "", Directory),
            )
            .unwrap();
        }
        for (remote_dir, own, other) in [
            ("/a/./b", "bucket-a", "bucket-c"),
            ("/a//b", "bucket-b", "bucket-a"),
            ("/a/b", "bucket-c", "bucket-b"),
        ] {
            let refused = apply("srv_alias_s3", remote_dir, ObjectStore, other).unwrap_err();
            assert!(
                refused.contains("changed since the preview"),
                "{remote_dir}: {refused}"
            );
            assert_eq!(apply("srv_alias_s3", remote_dir, ObjectStore, own), Ok(()));
        }
        // Trailing slash: the same prefix.
        assert_eq!(
            apply("srv_alias_s3", "/a/./b/", ObjectStore, "bucket-a"),
            Ok(())
        );
    }

    /// Round 2 of review on #1712 (thread 4905323491): a saved server whose
    /// type is edited between preview and apply keeps its binding. The
    /// record of `/a//b` made as an object store is not dropped by the
    /// apply's own key of `/a/b` as a hierarchical server (they may be one
    /// folder there): the apply is refused until a preview of its own,
    /// which replaces the old record. The same holds for the mark a moved
    /// local folder left.
    #[test]
    fn a_provider_type_change_never_drops_the_recorded_binding() {
        use crate::ai_core::credential_provider::RemotePaths::{Hierarchical, ObjectStore};
        use crate::mcp::pool::Served::Directory;
        let local = tempfile::tempdir().unwrap();
        let local_dir = local.path().to_string_lossy().into_owned();
        let scanned = super::preview_local_key(&local_dir);
        let apply = |profile: &str, remote_dir: &str, paths| {
            super::sync_runs_where_previewed(
                profile,
                &local_dir,
                remote_dir,
                false,
                &opened_shaped(profile, "destination", paths, "", Directory),
            )
        };

        super::record_sync_preview(
            &scanned,
            &local_dir,
            "/a//b",
            &opened_shaped("srv_retyped", "destination", ObjectStore, "", Directory),
        )
        .unwrap();
        for spelled in ["/a/b", "/a//b", "/a/./b"] {
            let refused = apply("srv_retyped", spelled, Hierarchical).unwrap_err();
            assert!(
                refused.contains("another kind of server"),
                "{spelled}: {refused}"
            );
        }
        assert_eq!(
            apply("srv_retyped", "/c", Hierarchical),
            Ok(()),
            "another folder is not bound by it"
        );
        assert_eq!(
            apply("srv_retyped", "/a//b", ObjectStore),
            Ok(()),
            "the kind the preview ran as still applies"
        );
        // A preview of its own as the new kind replaces the old record.
        super::record_sync_preview(
            &scanned,
            &local_dir,
            "/a/b",
            &opened_shaped("srv_retyped", "destination", Hierarchical, "", Directory),
        )
        .unwrap();
        assert_eq!(apply("srv_retyped", "/a//b", Hierarchical), Ok(()));
        assert!(
            apply("srv_retyped", "/a/b", ObjectStore).is_err(),
            "and the old kind no longer finds a record of its own"
        );

        // The mark of a preview whose local folder moved binds the aliases too.
        let notice = super::record_sync_preview(
            "/resolved/elsewhere",
            &local_dir,
            "/a//b",
            &opened_shaped(
                "srv_retyped_stale",
                "destination",
                ObjectStore,
                "",
                Directory,
            ),
        )
        .unwrap_err();
        assert!(notice.contains("not applicable"), "{notice}");
        let refused = apply("srv_retyped_stale", "/a/b", Hierarchical).unwrap_err();
        assert!(refused.contains("No completed preview"), "{refused}");
        super::record_sync_preview(
            &scanned,
            &local_dir,
            "/a/b",
            &opened_shaped(
                "srv_retyped_stale",
                "destination",
                Hierarchical,
                "",
                Directory,
            ),
        )
        .unwrap();
        assert_eq!(apply("srv_retyped_stale", "/a/b", Hierarchical), Ok(()));
    }

    /// Round 2 of review on #1712 (thread 4905323491): on a provider not
    /// established either way a folder with an empty or `.` segment is
    /// refused, a dry run included, before anything is connected to or
    /// recorded; the plain folder is bound as usual.
    #[test]
    fn an_unclassified_provider_refuses_an_alias_of_a_folder_it_cannot_bind() {
        use crate::ai_core::credential_provider::RemotePaths::Unclassified;
        use crate::mcp::pool::Served::Directory;
        let local = tempfile::tempdir().unwrap();
        let local_dir = local.path().to_string_lossy().into_owned();
        let opened = opened_shaped(
            "srv_unclassified",
            "destination",
            Unclassified,
            "",
            Directory,
        );
        for dry_run in [true, false] {
            let refused = super::sync_runs_where_previewed(
                "srv_unclassified",
                &local_dir,
                "/a/./b",
                dry_run,
                &opened,
            )
            .unwrap_err();
            assert!(refused.contains("Nothing was synced"), "{refused}");
            assert_eq!(
                super::sync_runs_where_previewed(
                    "srv_unclassified",
                    &local_dir,
                    "/a/b/",
                    dry_run,
                    &opened
                ),
                Ok(())
            );
        }
        assert!(super::record_sync_preview(
            &super::preview_local_key(&local_dir),
            &local_dir,
            "/a//b",
            &opened
        )
        .is_err());
    }

    /// CR13 round 3, decision 2: a provider not established either way
    /// refuses only a folder that is really ambiguous (an empty or `.`
    /// segment inside it). The root in every spelling, a plain nested folder,
    /// edge slashes and names that merely contain dots keep their key, bind
    /// to their preview and apply; every refusal comes before any record,
    /// and leaves the plain folder's sync untouched.
    #[test]
    fn an_unclassified_provider_keeps_plain_folders_and_refuses_only_ambiguous_ones() {
        use crate::ai_core::credential_provider::RemotePaths::Unclassified;
        use crate::mcp::pool::Served::Directory;
        let key = |dir: &str| super::RemoteKey::build(dir, Unclassified).map(|key| key.key);
        // Positive controls: the root, nested folders, edge slashes, dots in names.
        for root in ["", "/", "//", ".", "./", "/."] {
            assert_eq!(key(root).as_deref(), Ok("/"), "{root:?}");
        }
        for (spelled, plain) in [
            ("/a", "/a"),
            ("a", "/a"),
            ("/a/b", "/a/b"),
            ("a/b", "/a/b"),
            ("a/b/", "/a/b"),
            ("/a/b//", "/a/b"),
            ("/Docs/My Folder/report.v2", "/Docs/My Folder/report.v2"),
            ("/.config/a..b/", "/.config/a..b"),
        ] {
            assert_eq!(key(spelled).as_deref(), Ok(plain), "{spelled}");
        }
        // Negative: an empty or `.` segment, wherever it sits.
        let ambiguous = ["/a//b", "/a///b", "/a/./b", "./a", "/./a", "a/.", "/a/b/./"];
        for spelled in ambiguous {
            let refused = key(spelled).unwrap_err();
            assert!(
                refused.contains("Nothing was synced"),
                "{spelled}: {refused}"
            );
        }
        // Through the handler's two functions, with a record and an apply.
        let local = tempfile::tempdir().unwrap();
        let local_dir = local.path().to_string_lossy().into_owned();
        let scanned = super::preview_local_key(&local_dir);
        let opened = |destination: &str| {
            opened_shaped(
                "srv_unclassified_ctl",
                destination,
                Unclassified,
                "",
                Directory,
            )
        };
        let apply = |remote_dir: &str, destination: &str, dry_run: bool| {
            super::sync_runs_where_previewed(
                "srv_unclassified_ctl",
                &local_dir,
                remote_dir,
                dry_run,
                &opened(destination),
            )
        };
        for spelled in ambiguous {
            for dry_run in [true, false] {
                assert!(apply(spelled, "collection-a", dry_run)
                    .unwrap_err()
                    .contains("Nothing was synced"));
            }
            assert!(
                super::record_sync_preview(&scanned, &local_dir, spelled, &opened("collection-a"))
                    .is_err(),
                "{spelled}"
            );
        }
        // Nothing was recorded or marked by the refusals: a plain folder
        // applies as a sync never previewed does.
        assert_eq!(apply("/a/b", "collection-a", false), Ok(()));
        for folder in ["/a/b", "/"] {
            super::record_sync_preview(&scanned, &local_dir, folder, &opened("collection-a"))
                .unwrap();
        }
        for spelled in ["/a/b", "a/b/", "/a/b//"] {
            assert_eq!(apply(spelled, "collection-a", false), Ok(()), "{spelled}");
            assert_eq!(apply(spelled, "collection-a", true), Ok(()), "{spelled}");
            let refused = apply(spelled, "collection-b", false).unwrap_err();
            assert!(
                refused.contains("changed since the preview"),
                "{spelled}: {refused}"
            );
        }
        for root in ["", "/", "."] {
            assert_eq!(apply(root, "collection-a", false), Ok(()), "{root:?}");
            assert!(apply(root, "collection-b", false)
                .unwrap_err()
                .contains("changed since the preview"));
        }
    }

    /// Round 2 of review on #1712 (thread 4905319306): the destination
    /// digest of a WebDAV address ignores its trailing slash, which holds
    /// only for a folder. With the digest equal, an apply is the preview's
    /// resource when the address is spelled the same and serves the same
    /// mode, or when both ran as confirmed folders; a file at `/item` and a
    /// folder at `/item/` are two trees in either direction. Before the
    /// connect's discovery (`Unknown`) the check defers to the one after it.
    #[test]
    fn a_webdav_address_is_one_resource_only_between_two_confirmed_folders() {
        use crate::ai_core::credential_provider::RemotePaths::Hierarchical;
        use crate::mcp::pool::Served::{Directory, File, Unknown};
        let local = tempfile::tempdir().unwrap();
        let local_dir = local.path().to_string_lossy().into_owned();
        let scanned = super::preview_local_key(&local_dir);
        let at = |literal: &str, served| {
            opened_shaped("srv_modes", "collection", Hierarchical, literal, served)
        };
        let check = |literal: &str, served| {
            super::sync_runs_where_previewed(
                "srv_modes",
                &local_dir,
                "/",
                false,
                &at(literal, served),
            )
        };
        let mode_refusal = |result: Result<(), String>, what: &str| {
            let refused = result.unwrap_err();
            assert!(
                refused.contains("another kind of resource"),
                "{what}: {refused}"
            );
        };

        // A folder was previewed at `u/item/`.
        super::record_sync_preview(&scanned, &local_dir, "/", &at("u/item/", Directory)).unwrap();
        assert_eq!(check("u/item/", Directory), Ok(()), "unchanged");
        assert_eq!(
            check("u/item", Directory),
            Ok(()),
            "folder to folder, one slash apart"
        );
        assert_eq!(check("u/item", Unknown), Ok(()), "before discovery");
        mode_refusal(check("u/item", File), "file at the other spelling");
        mode_refusal(check("u/item/", File), "file at the same spelling");

        // A file was previewed at `u/item`.
        super::record_sync_preview(&scanned, &local_dir, "/", &at("u/item", File)).unwrap();
        assert_eq!(check("u/item", File), Ok(()), "unchanged");
        assert_eq!(check("u/item/", Unknown), Ok(()), "before discovery");
        mode_refusal(check("u/item/", Directory), "folder at the other spelling");
        mode_refusal(check("u/item", Directory), "folder at the same spelling");
        mode_refusal(check("u/item/", File), "a file is not a folder by a slash");

        // A preview that never learned its mode matches nothing but itself.
        super::record_sync_preview(&scanned, &local_dir, "/", &at("u/item/", Unknown)).unwrap();
        mode_refusal(
            check("u/item", Directory),
            "unknown preview, other spelling",
        );
        mode_refusal(
            check("u/item/", Directory),
            "unknown preview, same spelling",
        );

        // Another collection is refused by the digest, as before.
        let moved = super::sync_runs_where_previewed(
            "srv_modes",
            &local_dir,
            "/",
            false,
            &opened_shaped("srv_modes", "other", Hierarchical, "u/item/", Directory),
        )
        .unwrap_err();
        assert!(moved.contains("changed since the preview"), "{moved}");
    }

    /// A preview and an apply of one sync share their record however the
    /// call spelled it: the server by name or by id (one resolved profile),
    /// the local folder with a trailing separator, the remote folder with
    /// doubled or trailing slashes. An apply by id after a preview by name,
    /// on a folder that moved since without this call moving it, is refused
    /// (review on #1712); another profile or another folder is another sync.
    #[test]
    fn a_sync_preview_and_apply_share_one_record_however_they_are_spelled() {
        use crate::mcp::pool::OpenedAt;
        let local = tempfile::tempdir().unwrap();
        let local_dir = local.path().to_string_lossy().into_owned();
        let at = |profile: &str, folder: &str| OpenedAt {
            shape: Default::default(),
            profile_id: profile.to_string(),
            start_folder: folder.to_string(),
            moved_by_this_connect: false,
            endpoint: Some("https://dav.example.test/dav".to_string()),
            login: crate::mcp::pool::VaultLogin::default(),
            anonymous: false,
            destination: String::new(),
        };
        assert_eq!(
            super::sync_runs_where_previewed(
                "dav",
                &local_dir,
                "/docs/",
                true,
                &at("srv_spelled", "/")
            ),
            Ok(())
        );
        // The completed preview publishes its record (comment 4893376656):
        // the handler calls `record_sync_preview` only after a usable dry
        // run, never the dry-run check above.
        super::record_sync_preview(
            &super::preview_local_key(&local_dir),
            &local_dir,
            "/docs/",
            &at("srv_spelled", "/"),
        )
        .unwrap();
        let refused = super::sync_runs_where_previewed(
            "srv_spelled",
            &format!("{local_dir}/"),
            "//docs",
            false,
            &at("srv_spelled", "/dav/"),
        )
        .unwrap_err();
        assert!(refused.contains("preview again"), "{refused}");
        // A later dry-run check against the moved folder (the check half of
        // a dry run that then times out) records nothing either: the apply
        // at `/dav/` is still refused against the kept record of `/`.
        assert_eq!(
            super::sync_runs_where_previewed(
                "dav",
                &local_dir,
                "/docs/",
                true,
                &at("srv_spelled", "/dav/")
            ),
            Ok(())
        );
        assert!(super::sync_runs_where_previewed(
            "srv_spelled",
            &local_dir,
            "/docs",
            false,
            &at("srv_spelled", "/dav/")
        )
        .is_err());
        assert_eq!(
            super::sync_runs_where_previewed(
                "srv_spelled",
                &local_dir,
                "/docs",
                false,
                &at("srv_spelled", "/")
            ),
            Ok(()),
            "the folder the preview showed"
        );
        // Another profile is another sync: it needs its own completed
        // preview, and with one recorded at the folder it opens, its apply
        // runs there.
        super::record_sync_preview(
            &super::preview_local_key(&local_dir),
            &local_dir,
            "/docs",
            &at("srv_other", "/dav/"),
        )
        .unwrap();
        assert_eq!(
            super::sync_runs_where_previewed(
                "other",
                &local_dir,
                "/docs",
                false,
                &at("srv_other", "/dav/")
            ),
            Ok(()),
            "another profile is another sync"
        );
        assert!(super::sync_runs_where_previewed(
            "srv_other",
            &local_dir,
            "/docs",
            false,
            &at("srv_other", "/")
        )
        .is_err());
        // Another remote folder is another sync too.
        super::record_sync_preview(
            &super::preview_local_key(&local_dir),
            &local_dir,
            "/photos",
            &at("srv_spelled", "/dav/"),
        )
        .unwrap();
        assert_eq!(
            super::sync_runs_where_previewed(
                "srv_spelled",
                &local_dir,
                "/photos",
                false,
                &at("srv_spelled", "/dav/")
            ),
            Ok(()),
            "another remote folder is another sync"
        );
    }

    /// `aeroftp_check_tree` drops the pool only when the walk's typed flag
    /// says the session is dead. The first failure sentence is not the
    /// decision, even when it contains a transport phrase.
    #[tokio::test]
    async fn pooled_session_action_dead_check_session_is_removed() {
        use crate::providers::probe_fake::ProbeFake;
        use crate::sync_core::ScanBoundaries;

        let pool = super::ConnectionPool::new(4, std::time::Duration::from_secs(300));
        pool.insert_for_test("srv_probe", "probe", Box::new(ProbeFake::new()))
            .await;
        let kept = ScanBoundaries {
            first_failure: Some(
                "failed to list /remote/broken pipe: Permission denied: /remote/broken pipe"
                    .to_string(),
            ),
            transport_failure: false,
            ..ScanBoundaries::default()
        };
        super::release_checked_session(&pool, "probe", &kept).await;
        assert_eq!(pool.status().await.len(), 1);
        let dead = ScanBoundaries {
            first_failure: kept.first_failure.clone(),
            transport_failure: true,
            ..ScanBoundaries::default()
        };
        super::release_checked_session(&pool, "probe", &dead).await;
        assert!(pool.status().await.is_empty());
    }

    /// A link is a gap without being a failure: no walk follows one, so the
    /// subtree behind it was never compared, while `list_errors` stays 0 and
    /// `truncated` stays false. `{side}_scan_incomplete` has to see it, or the
    /// result would report a complete scan in the same object that lists the
    /// path it did not cover.
    ///
    /// A guard rather than a red-then-green test: these keys are new, so there
    /// was nothing to be red. What it pins is the term that would be dropped
    /// first by anyone simplifying the helper into `is_complete()`.
    #[test]
    fn requested103_mcp_factory_and_summary_report_policy_denials() {
        let home = tempfile::tempdir().unwrap();
        let scope = super::mcp_local_access_with_policy(
            home.path().to_str().unwrap(),
            super::security::McpLocalPathPolicy::for_home(home.path()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            scope
                .validate_relative(".ssh/new/key")
                .unwrap_err()
                .rel_path,
            ".ssh"
        );
        let denied = crate::sync_core::UnseenPath {
            rel_path: ".ssh".into(),
            reason: "policy_denied",
            is_dir: None,
        };
        let report = crate::sync_core::SyncReport {
            unseen_paths: vec![denied.clone()],
            ..Default::default()
        };
        let boundaries = crate::sync_core::ScanBoundaries {
            unseen: vec![denied],
            ..Default::default()
        };
        let health = crate::sync_core::ScanCompleteness::default();
        for summary in [true, false] {
            let sync = super::sync_boundaries_json(&report, summary);
            assert_eq!(sync["policy_denied_total"], 1);
            assert_eq!(sync["unseen_paths_total"], 1);
            assert_eq!(sync.contains_key("unseen_paths"), !summary);
            let check = super::check_boundaries_json(
                (&health, &boundaries),
                (&health, &Default::default()),
                summary,
            );
            assert_eq!(check["local_policy_denied_total"], 1);
            assert_eq!(check["local_scan_incomplete"], true);
        }
    }

    #[test]
    fn requested103_check_tree_partial_observations_and_policy_refusal() {
        let home = tempfile::tempdir().unwrap();
        let opts = crate::sync_core::ScanOptions {
            local_access: Some(
                super::mcp_local_access_with_policy(
                    home.path().to_str().unwrap(),
                    super::security::McpLocalPathPolicy::for_home(home.path()).unwrap(),
                )
                .unwrap(),
            ),
            ..Default::default()
        };
        for side in ["local", "remote"] {
            for reason in [
                "entry_cap",
                "cancelled",
                "list_error",
                "depth_limit",
                "scan_session_lost",
                "policy_denied",
            ] {
                let mut local = crate::sync_core::ScanBoundaries::default();
                let mut remote = crate::sync_core::ScanBoundaries::default();
                if side == "local" {
                    local.unbounded = Some(reason);
                } else {
                    remote.unbounded = Some(reason);
                }
                let mut locals = vec![crate::sync_core::LocalEntry {
                    rel_path: "allowed.txt".into(),
                    size: 1,
                    mtime: None,
                    sha256: None,
                }];
                let mut remotes = Vec::new();
                let result = super::bound_check_tree(
                    home.path().to_str().unwrap(),
                    &opts,
                    &mut locals,
                    &mut remotes,
                    &mut local,
                    &remote,
                );
                if reason == "policy_denied" {
                    assert!(result.unwrap_err().contains("policy_denied"));
                } else {
                    result.unwrap();
                    let diff = crate::sync_core::compare_trees(&locals, &remotes, false);
                    assert_eq!(diff.missing_remote_count(), 1);
                    for summary in [false, true] {
                        let keys = super::check_boundaries_json(
                            (&Default::default(), &local),
                            (&Default::default(), &remote),
                            summary,
                        );
                        assert_eq!(keys[&format!("{side}_scan_incomplete")], true);
                    }
                }
            }
        }
    }

    #[test]
    fn requested103_check_tree_policy_failure_cannot_be_masked_by_entry_cap() {
        let home = tempfile::tempdir().unwrap();
        let opts = crate::sync_core::ScanOptions {
            local_access: Some(
                super::mcp_local_access_with_policy(
                    home.path().to_str().unwrap(),
                    super::security::McpLocalPathPolicy::for_home(home.path()).unwrap(),
                )
                .unwrap(),
            ),
            max_entries: Some(0),
            ..Default::default()
        };
        let mut locals = vec![crate::sync_core::LocalEntry {
            rel_path: ".ssh/key".into(),
            size: 1,
            mtime: None,
            sha256: None,
        }];
        let mut local = crate::sync_core::ScanBoundaries {
            unbounded: Some("entry_cap"),
            ..Default::default()
        };
        let result = super::bound_check_tree(
            home.path().to_str().unwrap(),
            &opts,
            &mut locals,
            &mut Vec::new(),
            &mut local,
            &Default::default(),
        );
        assert!(result.unwrap_err().contains("policy_denied"));
    }

    /// Empty inventories cannot reconstruct a denial the scanner discarded.
    /// Exercise real local and both remote scan routes before comparison.
    #[tokio::test]
    async fn requested103_check_tree_rejects_scanner_policy_budget_overflow() {
        use crate::sync_core::scan::{
            scan_local_tree_checked, scan_remote_tree_checked, tests::requested103_tree,
        };
        let home = tempfile::tempdir().unwrap();
        for rel in [".ssh", ".aws"] {
            std::fs::create_dir(home.path().join(rel)).unwrap();
        }
        let root = home.path().to_str().unwrap();
        let opts = crate::sync_core::ScanOptions {
            local_access: Some(
                super::mcp_local_access_with_policy(
                    root,
                    super::security::McpLocalPathPolicy::for_home(home.path()).unwrap(),
                )
                .unwrap(),
            ),
            max_entries: Some(1),
            ..Default::default()
        };
        for pool in [false, true] {
            let mut tree = requested103_tree(pool);
            tree.dirs
                .get_mut("/root")
                .unwrap()
                .retain(|entry| entry.name == ".ssh");
            tree.dirs
                .get_mut("/root")
                .unwrap()
                .push(crate::providers::RemoteEntry::directory(
                    ".aws".into(),
                    "/root/.aws".into(),
                ));
            let mut provider: Box<dyn crate::providers::StorageProvider> = Box::new(tree);
            let (locals, _, local) = scan_local_tree_checked(root, &opts);
            let (remotes, _, remote) =
                scan_remote_tree_checked(&mut provider, "/root", &opts).await;
            assert!(locals.is_empty() && remotes.is_empty());
            for (mut local, remote) in [(local, Default::default()), (Default::default(), remote)] {
                let result = super::bound_check_tree(
                    root,
                    &opts,
                    &mut locals.clone(),
                    &mut remotes.clone(),
                    &mut local,
                    &remote,
                );
                assert!(result.unwrap_err().contains("policy_denied"), "pool={pool}");
            }
        }
    }

    #[test]
    fn check_tree_result_counts_a_link_as_an_incomplete_scan() {
        let clean = crate::sync_core::ScanCompleteness::default();
        let no_gaps = crate::sync_core::ScanBoundaries::default();
        let with_link = crate::sync_core::ScanBoundaries {
            links: vec![crate::sync_core::SkippedLink {
                rel_path: "link".to_string(),
                link_target: None,
                is_dir: Some(true),
            }],
            ..Default::default()
        };

        let keys = super::check_boundaries_json((&clean, &no_gaps), (&clean, &with_link), false);

        assert_eq!(
            keys.get("remote_scan_incomplete"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(keys.get("remote_scan_errors"), Some(&serde_json::json!(0)));
        assert_eq!(
            keys.get("remote_scan_truncated"),
            Some(&serde_json::json!(false)),
            "the link is not a truncation and must not be reported as one"
        );
        assert_eq!(
            keys.get("remote_skipped_links_total"),
            Some(&serde_json::json!(1))
        );
        assert_eq!(
            keys.get("local_scan_incomplete"),
            Some(&serde_json::json!(false)),
            "the other side saw everything and must not be tarred with it"
        );
    }

    /// The counters are always there, zero included, and only the path lists
    /// come and go. A caller that has to check whether a key exists before
    /// reading it will not check.
    #[test]
    fn check_tree_result_always_carries_the_counters_and_drops_the_lists() {
        let clean = crate::sync_core::ScanCompleteness::default();
        let no_gaps = crate::sync_core::ScanBoundaries::default();

        let keys = super::check_boundaries_json((&clean, &no_gaps), (&clean, &no_gaps), false);

        for side in ["local", "remote"] {
            assert_eq!(
                keys.get(&format!("{side}_scan_incomplete")),
                Some(&serde_json::json!(false))
            );
            assert_eq!(
                keys.get(&format!("{side}_scan_errors")),
                Some(&serde_json::json!(0))
            );
            assert!(
                !keys.contains_key(&format!("{side}_skipped_links")),
                "an empty list adds no key: {keys:?}"
            );
        }

        let with_link = crate::sync_core::ScanBoundaries {
            links: vec![crate::sync_core::SkippedLink {
                rel_path: "link".to_string(),
                link_target: None,
                is_dir: Some(true),
            }],
            ..Default::default()
        };
        let summary = super::check_boundaries_json((&clean, &no_gaps), (&clean, &with_link), true);
        assert!(
            !summary.contains_key("remote_skipped_links"),
            "summary_only drops the list and keeps the counters: {summary:?}"
        );
        assert_eq!(
            summary.get("remote_skipped_links_total"),
            Some(&serde_json::json!(1))
        );
        assert_eq!(
            summary.get("remote_scan_incomplete"),
            Some(&serde_json::json!(true))
        );
    }

    /// The tool description is the contract an agent reads before calling, so
    /// the coverage keys have to be named there, not only in the payload.
    #[test]
    fn check_tree_description_documents_the_scan_coverage_keys() {
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_check_tree")
            .expect("aeroftp_check_tree registered");
        let desc = t.description;
        for needle in [
            "remote_scan_incomplete",
            "_policy_denied_total",
            "four counters (`{side}_scan_errors`, `{side}_policy_denied_total`) and four flags",
            "returns an error",
            "_skipped_links",
            "_unseen_paths",
            "summary_only",
        ] {
            assert!(
                desc.contains(needle),
                "description must name `{needle}`; was: {desc}"
            );
        }
        let checksum = &t.input_schema["properties"]["checksum"]["description"];
        assert!(
            checksum.to_string().contains("checksum_unverifiable"),
            "the size-only fallback of a checksum check must name its key; was: {checksum}"
        );
    }

    /// A tree with many symbolic links must not turn the `sync_tree` result into
    /// an unbounded array: each boundary list is capped, with its total and a
    /// truncation flag, and a tree without links adds no keys at all.
    #[test]
    fn sync_tree_result_caps_the_skipped_links_it_lists() {
        let cap = super::SYNC_BOUNDARIES_JSON_CAP;
        let report = crate::sync_core::SyncReport {
            skipped_links: (0..cap + 500)
                .map(|i| crate::sync_core::SkippedLink {
                    rel_path: format!("link{i}"),
                    link_target: None,
                    is_dir: Some(true),
                })
                .collect(),
            ..Default::default()
        };
        let keys = super::sync_boundaries_json(&report, false);
        assert_eq!(
            keys.get("skipped_links")
                .and_then(|v| v.as_array())
                .map(Vec::len),
            Some(cap)
        );
        assert_eq!(
            keys.get("skipped_links_total"),
            Some(&serde_json::json!(cap + 500))
        );
        assert_eq!(
            keys.get("skipped_links_truncated"),
            Some(&serde_json::json!(true))
        );
        let empty = super::sync_boundaries_json(&crate::sync_core::SyncReport::default(), false);
        assert!(empty.is_empty(), "a tree without links adds no keys");
    }

    /// `summary_only` exists to keep a response inside the MCP size limit by
    /// dropping the per-entry arrays, so the boundary lists go with them: two
    /// lists of `SYNC_BOUNDARIES_JSON_CAP` paths would defeat the mode that was
    /// asked for. The counters stay, because they are what tells the caller the
    /// run left paths alone, and they cost two numbers and a flag.
    #[test]
    fn sync_tree_result_keeps_only_the_boundary_counters_under_summary_only() {
        let report = crate::sync_core::SyncReport {
            skipped_links: (0..3)
                .map(|i| crate::sync_core::SkippedLink {
                    rel_path: format!("link{i}"),
                    link_target: None,
                    is_dir: Some(true),
                })
                .collect(),
            unseen_paths: vec![crate::sync_core::UnseenPath {
                rel_path: "d1".to_string(),
                reason: "list_error",
                is_dir: Some(true),
            }],
            ..Default::default()
        };
        let keys = super::sync_boundaries_json(&report, true);
        assert!(
            !keys.contains_key("skipped_links") && !keys.contains_key("unseen_paths"),
            "summary_only must not carry the arrays: {keys:?}"
        );
        assert_eq!(keys.get("skipped_links_total"), Some(&serde_json::json!(3)));
        assert_eq!(
            keys.get("skipped_links_truncated"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(keys.get("unseen_paths_total"), Some(&serde_json::json!(1)));
        assert_eq!(
            keys.get("unseen_paths_truncated"),
            Some(&serde_json::json!(false))
        );
        let empty = super::sync_boundaries_json(&crate::sync_core::SyncReport::default(), true);
        assert!(empty.is_empty(), "a tree without either adds no keys");
    }

    /// The paths a run's scans could not see reach the `sync_tree` result as a
    /// list of their own, each named with the reason it was not seen.
    #[test]
    fn sync_tree_result_lists_the_unseen_paths() {
        let report = crate::sync_core::SyncReport {
            unseen_paths: vec![crate::sync_core::UnseenPath {
                rel_path: "d1".to_string(),
                reason: "list_error",
                is_dir: Some(true),
            }],
            ..Default::default()
        };
        let keys = super::sync_boundaries_json(&report, false);
        assert_eq!(
            keys.get("unseen_paths"),
            Some(&serde_json::json!([{ "rel_path": "d1", "reason": "list_error" }]))
        );
        assert_eq!(keys.get("unseen_paths_total"), Some(&serde_json::json!(1)));
        assert_eq!(
            keys.get("unseen_paths_truncated"),
            Some(&serde_json::json!(false))
        );
        assert!(
            !keys.contains_key("skipped_links"),
            "no links, no link keys"
        );
    }

    #[test]
    fn read_preview_rejects_directories() {
        let err = validate_read_preview_target(true, 0, 5 * 1024).unwrap_err();
        assert!(err.contains("Cannot read a directory"));
    }

    #[test]
    fn read_preview_rejects_file_larger_than_hard_cap() {
        // Only files above the absolute hard cap are rejected; smaller files
        // are truncated silently downstream.
        let err =
            validate_read_preview_target(false, MAX_READ_PREVIEW_BYTES + 1, 16 * 1024).unwrap_err();
        assert!(err.contains("File too large for preview"));
        assert!(err.contains(&format!("Hard cap: {} KB", MAX_READ_PREVIEW_BYTES / 1024)));
    }

    #[test]
    fn read_preview_accepts_file_inside_window() {
        assert!(validate_read_preview_target(false, 4096, 5 * 1024).is_ok());
    }

    #[test]
    fn read_preview_accepts_file_over_window_but_under_hard_cap() {
        // 32 KB file with a 16 KB caller window is now accepted: callers
        // get a truncated preview instead of a hard error.
        assert!(validate_read_preview_target(false, 32 * 1024, 16 * 1024).is_ok());
    }

    #[test]
    fn read_preview_accepts_large_file_when_window_extended() {
        // With preview_kb=1024 (hard cap), a 900 KB file must pass.
        assert!(validate_read_preview_target(false, 900 * 1024, MAX_READ_PREVIEW_BYTES).is_ok());
    }

    #[test]
    fn delete_tool_schema_exposes_recursive_flag() {
        let delete_tool = tool_definitions()
            .into_iter()
            .find(|tool| tool.name == "aeroftp_delete")
            .expect("delete tool definition");

        let recursive = delete_tool
            .input_schema
            .get("properties")
            .and_then(|props| props.get("recursive"));

        assert!(recursive.is_some());
    }

    /// An invalid exclude pattern is named before any scan or connection. The
    /// scans fail closed on one anyway, but an agent was told only that the
    /// scan was incomplete, never which pattern to fix.
    #[tokio::test]
    async fn check_tree_and_sync_tree_name_an_invalid_exclude_pattern() {
        let pool = std::sync::Arc::new(super::super::pool::ConnectionPool::new(
            10,
            std::time::Duration::from_secs(300),
        ));
        let limiter = super::security::RateLimiter::new();
        let local = tempfile::tempdir().unwrap();
        for tool in ["aeroftp_check_tree", "aeroftp_sync_tree"] {
            let args = serde_json::json!({
                "server": "no-such-profile",
                "local_dir": local.path().to_string_lossy(),
                "remote_dir": "/remote",
                "direction": "upload",
                "exclude": ["ok", "a[b"],
            });
            let (result, is_error) = super::execute_tool(tool, &args, &pool, &limiter, None).await;
            assert!(is_error, "{tool}: {result}");
            assert!(
                result.to_string().contains("invalid exclude pattern 'a[b'"),
                "{tool}: {result}"
            );
        }
    }

    #[tokio::test]
    async fn mcp_tree_compare_and_download_never_touch_saved_versions() {
        use crate::providers::{probe_fake::ProbeFake, StorageProvider};
        use crate::sync_core::{
            compare_trees, scan_local_tree_checked, scan_remote_tree_checked, sync_tree_core,
            NoopProgressSink, ScanOptions, SyncDirection, SyncOptions,
        };

        let local = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            (".aeroversions/a~20270101-100000.txt", &b"root"[..]),
            (
                "cloud/.aeroversions/docs/b~20270101-100000.txt",
                &b"nested"[..],
            ),
            ("keep.txt", &b"keep"[..]),
            ("orphan.txt", &b"old"[..]),
        ] {
            let path = local.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let fake = ProbeFake::new()
            .with_file("/remote/keep.txt", 4)
            .with_file("/remote/.aeroversions/old.txt", 5)
            .listing_folders();
        let mut provider: Box<dyn StorageProvider> = Box::new(fake);
        // The server shows the folder and the version in it: only the rule
        // keeps a scan out of them.
        let root = provider.list("/remote").await.unwrap();
        assert!(root.iter().any(|e| e.is_dir && e.name == ".aeroversions"));
        let held = provider.list("/remote/.aeroversions").await.unwrap();
        assert_eq!(held[0].path, "/remote/.aeroversions/old.txt");
        let scan = ScanOptions::default();

        let (locals, local_scan, _) =
            scan_local_tree_checked(local.path().to_str().unwrap(), &scan);
        let (remotes, remote_scan, _) =
            scan_remote_tree_checked(&mut provider, "/remote", &scan).await;
        let diff = compare_trees(&locals, &remotes, false);

        assert!(local_scan.is_complete());
        assert!(remote_scan.is_complete());
        assert!(diff
            .matches
            .iter()
            .chain(diff.differ.iter())
            .chain(diff.missing_local.iter())
            .chain(diff.missing_remote.iter())
            .all(|entry| !entry.rel_path.contains(".aeroversions")));

        let options = SyncOptions {
            direction: SyncDirection::Download,
            delete_orphans: true,
            ..SyncOptions::default()
        };
        let report = sync_tree_core(
            &mut provider,
            local.path().to_str().unwrap(),
            "/remote",
            &options,
            &mut NoopProgressSink,
        )
        .await;

        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!((report.downloaded, report.deleted), (0, 1));
        assert!(!local.path().join(".aeroversions/old.txt").exists());
        assert_eq!(
            std::fs::read(local.path().join(".aeroversions/a~20270101-100000.txt")).unwrap(),
            b"root"
        );
        assert_eq!(
            std::fs::read(
                local
                    .path()
                    .join("cloud/.aeroversions/docs/b~20270101-100000.txt")
            )
            .unwrap(),
            b"nested"
        );
        assert!(!local.path().join("orphan.txt").exists());
    }

    /// The result names the folders of saved versions it did not copy: those of
    /// the side it reads from, in a preview too, and none the caller excluded.
    #[tokio::test]
    async fn sync_tree_names_the_saved_versions_it_does_not_copy() {
        use crate::providers::{probe_fake::ProbeFake, StorageProvider};
        use crate::sync_core::{
            sync_tree_core, NoopProgressSink, ScanOptions, SyncDirection, SyncOptions,
        };

        let here = "cloud/.aeroversions";
        let there = ".aeroversions";
        for dry_run in [true, false] {
            for (direction, excluded, expected) in [
                (SyncDirection::Upload, "", vec![here]),
                (SyncDirection::Download, "", vec![there]),
                (SyncDirection::Both, "", vec![there, here]),
                (SyncDirection::Both, "cloud", vec![there]),
                (SyncDirection::Both, ".aeroversions", vec![]),
            ] {
                let local = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(local.path().join(here)).unwrap();
                std::fs::write(local.path().join(here).join("b.txt"), b"saved").unwrap();
                std::fs::write(local.path().join("keep.txt"), b"keep").unwrap();
                let mut provider: Box<dyn StorageProvider> = Box::new(
                    ProbeFake::new()
                        .with_file("/remote/keep.txt", 4)
                        .with_file("/remote/.aeroversions/old.txt", 5)
                        .listing_folders(),
                );
                let options = SyncOptions {
                    direction,
                    dry_run,
                    scan: ScanOptions {
                        exclude_patterns: vec![excluded.to_string()],
                        ..ScanOptions::default()
                    },
                    ..SyncOptions::default()
                };

                let report = sync_tree_core(
                    &mut provider,
                    local.path().to_str().unwrap(),
                    "/remote",
                    &options,
                    &mut NoopProgressSink,
                )
                .await;

                let case = format!("{direction:?}, dry run {dry_run}, exclude {excluded:?}");
                assert!(report.errors.is_empty(), "{case}: {:?}", report.errors);
                assert_eq!(report.saved_versions, expected, "{case}");
                let keys = super::sync_boundaries_json(&report, false);
                assert_eq!(
                    keys.get("saved_versions_skipped"),
                    (!expected.is_empty())
                        .then(|| serde_json::json!(expected))
                        .as_ref(),
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn registry_exposes_parity_tools() {
        let tools = tool_definitions();
        let names: Vec<&str> = tools.iter().map(|t| t.name).collect();
        for required in [
            "aeroftp_close_connection",
            "aeroftp_check_tree",
            "aeroftp_sync_tree",
        ] {
            assert!(
                names.contains(&required),
                "missing tool {} from registry",
                required
            );
        }
    }

    #[test]
    fn delete_many_registry_entry_is_present_and_destructive() {
        use super::{tool_definitions, RateCategory};
        let entry = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_delete_many")
            .expect("delete_many tool should be registered");
        assert!(matches!(entry.category, RateCategory::Destructive));
        let paths = entry
            .input_schema
            .get("properties")
            .and_then(|p| p.get("paths"));
        assert!(paths.is_some(), "delete_many must expose a paths[] schema");
    }

    #[test]
    fn list_servers_registry_entry_exposes_filters() {
        use super::tool_definitions;
        let entry = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_list_servers")
            .expect("list_servers tool should be registered");
        for needed in ["name_contains", "protocol", "limit", "offset"] {
            assert!(
                entry
                    .input_schema
                    .get("properties")
                    .and_then(|p| p.get(needed))
                    .is_some(),
                "list_servers schema missing '{}'",
                needed
            );
        }
    }

    #[test]
    fn sync_tree_schema_declares_direction_enum() {
        let sync = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_sync_tree")
            .expect("sync_tree tool");
        let direction = sync
            .input_schema
            .get("properties")
            .and_then(|p| p.get("direction"))
            .expect("direction property");
        let en = direction
            .get("enum")
            .and_then(|v| v.as_array())
            .expect("enum array");
        let variants: Vec<&str> = en.iter().filter_map(|v| v.as_str()).collect();
        assert!(variants.contains(&"upload"));
        assert!(variants.contains(&"download"));
        assert!(variants.contains(&"both"));
    }

    #[test]
    fn err_envelope_exposes_both_scalar_and_array() {
        let (payload, is_error) = super::err("boom".to_string());
        assert!(is_error);
        assert_eq!(payload.get("error").and_then(|v| v.as_str()), Some("boom"));
        let arr = payload
            .get("errors")
            .and_then(|v| v.as_array())
            .expect("errors array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].get("message").and_then(|v| v.as_str()), Some("boom"));
    }

    #[test]
    fn err_envelope_scrubs_secrets() {
        // MCP-02: an error that reflects a bearer token / API key (whether from a
        // provider response or echoed user input) must be redacted before it lands
        // in the model-facing tool result.
        let (payload, is_error) = super::err(
            "Invalid direction 'Bearer sk-abcdefghijklmnopqrstuvwxyz123456'".to_string(),
        );
        assert!(is_error);
        let scalar = payload.get("error").and_then(|v| v.as_str()).unwrap();
        assert!(
            scalar.contains("[REDACTED]"),
            "scalar error not scrubbed: {scalar}"
        );
        assert!(
            !scalar.contains("sk-abcdefghijklmnopqrstuvwxyz123456"),
            "raw token leaked in scalar: {scalar}"
        );
        let arr_msg = payload
            .get("errors")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap();
        assert!(
            !arr_msg.contains("sk-abcdefghijklmnopqrstuvwxyz123456"),
            "raw token leaked in errors[]: {arr_msg}"
        );
    }

    /// The errors of single files do not go through `err`.
    #[test]
    fn sync_errors_leave_out_the_words_of_a_refused_sign_in() {
        let failed = |message: &str| crate::sync::SyncError {
            rel_path: "a/b.txt".to_string(),
            operation: "upload",
            message: message.to_string(),
            decision_policy: Default::default(),
        };
        let said = super::sync_errors(&[
            failed("530 Login incorrect: FIXTUREWORD"),
            failed("552 Quota exceeded on the volume"),
        ]);
        let refused = said[0]["message"].as_str().unwrap();
        assert!(refused.contains("refused the sign-in"), "{refused}");
        assert!(!refused.contains("FIXTUREWORD"), "{refused}");
        // Any other error keeps its words, and each its file.
        assert_eq!(said[1]["message"], "552 Quota exceeded on the volume");
        assert!(said
            .iter()
            .all(|e| e["path"] == "a/b.txt" && e["operation"] == "upload"));
    }

    #[test]
    fn err_envelope_leaves_out_the_words_of_a_refused_sign_in() {
        let (payload, _) = super::err("530 Login incorrect: FIXTUREWORD".to_string());
        let said = payload.to_string();
        assert!(said.contains("refused the sign-in"), "{said}");
        assert!(!said.contains("FIXTUREWORD"), "{said}");
    }

    #[test]
    fn mcp_info_exposes_expected_fields() {
        let info = super::build_mcp_info();
        let obj = info.as_object().expect("mcp_info is a JSON object");
        // Always-present fields.
        for key in ["pid", "version", "uptime_secs", "started_at"] {
            assert!(obj.contains_key(key), "missing required field: {key}");
        }
        // Version must match the crate version that was compiled in.
        assert_eq!(
            obj.get("version").and_then(|v| v.as_str()),
            Some(env!("CARGO_PKG_VERSION"))
        );
        // pid must be non-zero. `u32` on Unix, still > 0 in any real process.
        assert!(obj.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) > 0);
        // uptime must be non-negative. (Captured lazily on first access,
        // so in a unit test this may be 0.)
        assert!(
            obj.get("uptime_secs")
                .and_then(|v| v.as_i64())
                .unwrap_or(-1)
                >= 0
        );
        // Best-effort fields are present but may be null on some platforms.
        for key in ["binary_path", "binary_mtime", "binary_size"] {
            assert!(obj.contains_key(key), "missing best-effort field: {key}");
        }
    }

    #[test]
    fn mcp_info_registry_entry_is_read_only_and_requires_nothing() {
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_mcp_info")
            .expect("aeroftp_mcp_info tool registered");
        assert_eq!(t.category, super::RateCategory::ReadOnly);
        let required = t
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .expect("required array");
        assert!(required.is_empty(), "tool should take no arguments");
    }

    #[test]
    fn transfer_stats_reports_unavailable_when_no_job_ran() {
        let v = super::render_transfer_stats(None);
        assert_eq!(v["available"], serde_json::json!(false));
        assert!(
            v.get("stats").is_none(),
            "absent job must not render a fabricated zero snapshot"
        );
    }

    #[test]
    fn transfer_stats_serializes_the_snapshot_when_present() {
        use crate::transfer_dag::{EngineTransferStats, TransferDagMetrics};
        let m = TransferDagMetrics {
            bytes_transferred: 4096,
            slot_peak: 4,
            ..Default::default()
        };
        let stats = EngineTransferStats::from_job(m, 250, None);
        let v = super::render_transfer_stats(Some(&stats));
        assert_eq!(v["available"], serde_json::json!(true));
        assert_eq!(v["stats"]["wall_clock_ms"], serde_json::json!(250));
        assert_eq!(
            v["stats"]["metrics"]["bytes_transferred"],
            serde_json::json!(4096)
        );
        assert_eq!(v["stats"]["metrics"]["slot_peak"], serde_json::json!(4));
        // `resources` is `None` here, so it is omitted (skip_serializing_if),
        // never serialized as a fabricated zero delta.
        assert!(v["stats"].get("resources").is_none());
    }

    #[test]
    fn transfer_stats_registry_entry_is_read_only_and_requires_nothing() {
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_transfer_stats")
            .expect("aeroftp_transfer_stats tool registered");
        assert_eq!(t.category, super::RateCategory::ReadOnly);
        let required = t
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .expect("required array");
        assert!(required.is_empty(), "tool should take no arguments");
    }

    #[test]
    fn build_plan_by_op_groups_and_caps_per_bucket() {
        let entries = vec![
            super::PlanEntry {
                op: "upload".into(),
                path: "a".into(),
                reason: "dry-run".into(),
                bytes: 1,
                decision_policy: "mtime".into(),
            },
            super::PlanEntry {
                op: "upload".into(),
                path: "b".into(),
                reason: "dry-run".into(),
                bytes: 2,
                decision_policy: "mtime".into(),
            },
            super::PlanEntry {
                op: "upload".into(),
                path: "c".into(),
                reason: "dry-run".into(),
                bytes: 3,
                decision_policy: "mtime".into(),
            },
            super::PlanEntry {
                op: "delete_remote".into(),
                path: "x".into(),
                reason: "dry-run".into(),
                bytes: 0,
                decision_policy: "size_only".into(),
            },
            super::PlanEntry {
                op: "skip".into(),
                path: "y".into(),
                reason: "identical size".into(),
                bytes: 0,
                decision_policy: "size_only".into(),
            },
        ];
        // Cap at 2 to exercise truncation.
        let (by_op, truncated, totals) = super::build_plan_by_op(&entries, 2);
        let uploads = by_op.get("upload").and_then(|v| v.as_array()).unwrap();
        assert_eq!(uploads.len(), 2);
        assert_eq!(totals.get("upload").and_then(|v| v.as_u64()), Some(3));
        assert_eq!(
            truncated.get("upload").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(totals.get("delete").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(
            truncated.get("delete").and_then(|v| v.as_bool()),
            Some(false)
        );
        assert_eq!(
            uploads[0].get("decision_policy").and_then(|v| v.as_str()),
            Some("mtime")
        );
        // `skip` bucket gets the unknown-op entry.
        assert_eq!(totals.get("skip").and_then(|v| v.as_u64()), Some(1));
    }

    #[test]
    fn sync_tree_schema_exposes_plan_by_op_hint_in_description() {
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_sync_tree")
            .unwrap();
        assert!(
            t.description.contains("plan_by_op"),
            "sync_tree description should mention plan_by_op"
        );
        assert!(t.description.contains("policy_denied_total"));
    }

    #[test]
    fn sync_tree_schema_exposes_delta_policy_enum() {
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_sync_tree")
            .unwrap();
        let props = t
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("properties");
        let delta_policy = props
            .get("delta_policy")
            .and_then(|v| v.as_object())
            .expect("delta_policy property");
        let variants = delta_policy
            .get("enum")
            .and_then(|v| v.as_array())
            .expect("delta_policy enum");
        let variants: Vec<&str> = variants.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(
            variants,
            vec!["disabled", "size_only", "mtime", "hash", "delta"]
        );
    }

    #[test]
    fn sync_tree_description_documents_delta_files_breakdown() {
        // PR-T03 contract: the tool description must tell consuming
        // agents about `summary.delta_files[]`, its 500-entry cap, and
        // the `summary.delta_files_truncated` flag. This is the MCP
        // surface that downstream tooling (ultrareview, mcp-inspector,
        // future UIs) reads to decide whether to parse the breakdown.
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_sync_tree")
            .expect("aeroftp_sync_tree registered");
        let desc = t.description;
        assert!(
            desc.contains("delta_files"),
            "description must mention delta_files breakdown; was: {desc}"
        );
        assert!(
            desc.contains("500"),
            "description must mention the 500-entry cap; was: {desc}"
        );
        assert!(
            desc.contains("delta_files_truncated"),
            "description must mention the truncation flag; was: {desc}"
        );
    }

    #[test]
    fn upload_tools_expose_no_clobber() {
        for name in ["aeroftp_upload_file", "aeroftp_upload_many"] {
            let t = tool_definitions()
                .into_iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("{name} registered"));
            let props = t
                .input_schema
                .get("properties")
                .and_then(|v| v.as_object())
                .expect("properties");
            // upload_file exposes it at the top level; upload_many exposes
            // both at the top level (default) and inside the item schema.
            if name == "aeroftp_upload_file" {
                assert!(props.contains_key("no_clobber"));
            } else {
                assert!(props.contains_key("no_clobber"));
                let items = props.get("items").and_then(|v| v.as_object()).unwrap();
                let item_schema = items.get("items").and_then(|v| v.as_object()).unwrap();
                let item_props = item_schema
                    .get("properties")
                    .and_then(|v| v.as_object())
                    .unwrap();
                assert!(item_props.contains_key("no_clobber"));
            }
        }
    }

    #[test]
    fn top_level_bucket_puts_root_files_under_root() {
        assert_eq!(super::top_level_bucket("README.md", 1), "_root");
        assert_eq!(super::top_level_bucket("/README.md", 1), "_root");
    }

    #[test]
    fn top_level_bucket_respects_depth() {
        assert_eq!(super::top_level_bucket("app/sub/inner/file.ts", 1), "app");
        assert_eq!(
            super::top_level_bucket("app/sub/inner/file.ts", 2),
            "app/sub"
        );
        assert_eq!(
            super::top_level_bucket("app/sub/inner/file.ts", 3),
            "app/sub/inner"
        );
    }

    #[test]
    fn top_level_bucket_clamps_depth_to_available_dirs() {
        // Only one directory level, asking for two → take what's available.
        assert_eq!(super::top_level_bucket("app/file.ts", 2), "app");
    }

    #[test]
    fn top_level_bucket_depth_zero_always_root() {
        assert_eq!(super::top_level_bucket("app/sub/file.ts", 0), "_root");
    }

    #[test]
    fn aggregate_by_top_level_produces_per_bucket_counts() {
        use crate::sync_core::{DiffEntry, DiffReport};
        let make = |rel: &str| DiffEntry {
            rel_path: rel.to_string(),
            local_size: None,
            remote_size: None,
            local_sha256: None,
            remote_checksum_alg: None,
            remote_checksum_hex: None,
            compare_method: None,
        };
        let diff = DiffReport {
            matches: vec![make("app/a.ts"), make("front/b.css")],
            differ: vec![make("app/sub/c.ts")],
            missing_local: vec![make("README.md")],
            missing_remote: vec![make("app/d.ts"), make("app/e.ts")],
        };
        let agg = super::aggregate_by_top_level(&diff, 1);
        let app = agg.get("app").and_then(|v| v.as_object()).expect("app");
        assert_eq!(app.get("match").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(app.get("differ").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(app.get("missing_remote").and_then(|v| v.as_u64()), Some(2));
        let front = agg.get("front").and_then(|v| v.as_object()).expect("front");
        assert_eq!(front.get("match").and_then(|v| v.as_u64()), Some(1));
        let root = agg.get("_root").and_then(|v| v.as_object()).expect("_root");
        assert_eq!(root.get("missing_local").and_then(|v| v.as_u64()), Some(1));
    }

    #[test]
    fn check_tree_and_sync_tree_expose_files_param() {
        for name in ["aeroftp_check_tree", "aeroftp_sync_tree"] {
            let t = tool_definitions()
                .into_iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("{name} registered"));
            let files = t
                .input_schema
                .get("properties")
                .and_then(|p| p.get("files"))
                .unwrap_or_else(|| panic!("{name} exposes `files`"));
            assert_eq!(files.get("type").and_then(|v| v.as_str()), Some("array"));
        }
    }

    #[test]
    fn check_tree_exposes_group_by_depth() {
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_check_tree")
            .expect("check_tree");
        let gbd = t
            .input_schema
            .get("properties")
            .and_then(|p| p.get("group_by_depth"))
            .expect("group_by_depth");
        assert_eq!(gbd.get("type").and_then(|v| v.as_str()), Some("integer"));
    }

    #[test]
    fn upload_many_registry_entry_is_present_and_mutative() {
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_upload_many")
            .expect("aeroftp_upload_many tool registered");
        let props = t
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("properties");
        for key in ["server", "items", "continue_on_error", "delay_ms"] {
            assert!(props.contains_key(key), "missing property: {key}");
        }
        // items schema must be an array of objects with local_path + remote_path.
        let items = props.get("items").expect("items schema");
        assert_eq!(items.get("type").and_then(|v| v.as_str()), Some("array"));
        let item_schema = items.get("items").expect("items.items");
        let item_props = item_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("item properties");
        for key in ["local_path", "remote_path", "create_parents"] {
            assert!(item_props.contains_key(key), "item missing: {key}");
        }
        let required = t
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .expect("required");
        let req: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
        assert!(req.contains(&"server"));
        assert!(req.contains(&"items"));
        assert_eq!(t.category, super::RateCategory::Mutative);
    }

    #[test]
    fn check_tree_and_sync_tree_expose_summary_only() {
        for name in ["aeroftp_check_tree", "aeroftp_sync_tree"] {
            let t = tool_definitions()
                .into_iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("tool {name} registered"));
            let so = t
                .input_schema
                .get("properties")
                .and_then(|p| p.get("summary_only"))
                .unwrap_or_else(|| panic!("{name} exposes summary_only"));
            assert_eq!(
                so.get("type").and_then(|v| v.as_str()),
                Some("boolean"),
                "{name}.summary_only must be boolean"
            );
        }
    }

    #[test]
    fn edit_tool_registry_entry_is_present_and_mutative() {
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_edit")
            .expect("aeroftp_edit tool should be registered");
        let props = t
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("properties");
        for key in [
            "server",
            "path",
            "find",
            "replace",
            "first",
            "allow_non_atomic",
        ] {
            assert!(props.contains_key(key), "missing property: {key}");
        }
        assert_eq!(
            props["allow_non_atomic"]
                .get("type")
                .and_then(|v| v.as_str()),
            Some("boolean")
        );
        let required = t
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .expect("required");
        let req: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
        for key in ["server", "path", "find", "replace"] {
            assert!(req.contains(&key), "missing required: {key}");
        }
        assert!(!req.contains(&"first"));
        assert!(!req.contains(&"allow_non_atomic"));
        assert_eq!(t.category, super::RateCategory::Mutative);
    }

    #[test]
    fn delete_tool_schema_accepts_path_and_paths() {
        let t = tool_definitions()
            .into_iter()
            .find(|t| t.name == "aeroftp_delete")
            .expect("delete tool");
        let props = t
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .expect("properties");
        assert!(props.contains_key("path"));
        assert!(props.contains_key("paths"));
        // Neither `path` nor `paths` should be in `required`.
        let required = t
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .expect("required");
        let req: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
        assert!(req.contains(&"server"));
        assert!(!req.contains(&"path"));
        assert!(!req.contains(&"paths"));
    }

    #[test]
    fn benchmark_schema_exposes_many_files_and_fanout_inputs() {
        let bench = tool_definitions()
            .into_iter()
            .find(|d| d.name == "aeroftp_benchmark")
            .expect("aeroftp_benchmark is defined");
        let props = bench.input_schema["properties"]
            .as_object()
            .expect("properties");
        for key in ["file_count", "file_size", "all_protocols"] {
            assert!(props.contains_key(key), "missing input '{}'", key);
        }
        // The MiB convention must be stated where the agent reads it, so the
        // MCP surface documents the same unit the CLI help shipped.
        let file_size_doc = props["file_size"]["description"].as_str().unwrap_or("");
        assert!(
            file_size_doc.contains("MEBIBYTES"),
            "file_size description must state the bare-number unit: {}",
            file_size_doc
        );
        // The CLI applies `--sizes`, `--runs` and `--operations` at every level
        // (`resolve_benchmark_config`), so an agent told they need
        // level=custom would switch to custom's 100 MiB x 3 runs of all five
        // operations to change one of them (#368).
        for key in ["sizes", "runs", "operations"] {
            let doc = props[key]["description"].as_str().unwrap_or("");
            assert!(
                !doc.contains("level=custom"),
                "{key} applies at every level, its description says otherwise: {doc}"
            );
        }
    }

    #[tokio::test]
    async fn benchmark_reaches_the_mcp_handler_when_the_core_tool_is_gui_only() {
        let pool = std::sync::Arc::new(super::super::pool::ConnectionPool::new(
            10,
            std::time::Duration::from_secs(300),
        ));
        let limiter = super::security::RateLimiter::new();
        let (result, is_error) = super::execute_tool(
            "aeroftp_benchmark",
            &serde_json::json!({}),
            &pool,
            &limiter,
            None,
        )
        .await;
        assert!(is_error, "{result}");
        assert!(
            result
                .to_string()
                .contains("Missing required argument: profile"),
            "{result}"
        );
    }

    #[test]
    fn parse_benchmark_skipped_lifts_reasons_off_stderr() {
        let stderr = concat!(
            "connecting\n",
            "skipped FileLu (webdav): mode 'webdav' needs its own credentials\n",
            "skipped FileLu (s3): mode 's3' needs its own credentials\n",
            "done\n"
        );
        let skipped = parse_benchmark_skipped(stderr);
        assert_eq!(skipped.len(), 2);
        assert_eq!(
            skipped[0],
            serde_json::json!("FileLu (webdav): mode 'webdav' needs its own credentials")
        );
    }
}
