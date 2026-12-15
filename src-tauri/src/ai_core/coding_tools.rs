// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Coding-agent specialized tool handlers.

use serde_json::{to_value, Value};
use tauri::Manager;

use crate::ai_core::local_tools::{get_str, get_str_opt, value_as_string_array};
use crate::ai_core::tools::{run_blocking_unless_cancelled, ToolCtx, ToolError};
use crate::coding_checkpoints::{
    create_checkpoint, restore_checkpoint, CreateCodingCheckpointRequest,
    RestoreCodingCheckpointRequest,
};
use crate::coding_checks::{run_check, run_verify, CodingRunCheckRequest, CodingVerifyRequest};
use crate::coding_diagnostics::{run_diagnostics, CodingDiagnosticsRequest};
use crate::coding_git::{
    git_commit, git_diff, git_log, git_show, git_stage, git_status, CodingGitCommitRequest,
    CodingGitDiffRequest, CodingGitLogRequest, CodingGitShowRequest, CodingGitStageRequest,
};
use crate::coding_patches::{apply_coding_patch, preview_coding_patch, ApplyCodingPatchRequest};
use crate::coding_search::{run_search, CodingSearchRequest};

pub async fn coding_checkpoint_create(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let app = ctx.tauri_app_handle().ok_or_else(|| {
        ToolError::Exec("coding_checkpoint_create is only available in the GUI".to_string())
    })?;
    let workspace_root = get_str(args, "workspace_root")?;
    let paths = value_as_string_array(args, "paths").map_err(|reason| ToolError::InvalidArgs {
        tool: "coding_checkpoint_create".to_string(),
        reason,
    })?;
    if paths.is_empty() {
        return Err(ToolError::InvalidArgs {
            tool: "coding_checkpoint_create".to_string(),
            reason: "paths cannot be empty".to_string(),
        });
    }

    let db = app.state::<crate::chat_history::ChatHistoryDb>();
    let mut conn = db.0.lock().unwrap_or_else(|e| {
        log::warn!("Chat history DB mutex was poisoned during checkpoint create: {e}");
        e.into_inner()
    });

    let checkpoint = create_checkpoint(
        &mut conn,
        CreateCodingCheckpointRequest {
            workspace_root,
            paths,
            session_id: ctx
                .session_id()
                .map(str::to_string)
                .or_else(|| get_str_opt(args, "session_id")),
            anchor_message_id: get_str_opt(args, "anchor_message_id"),
            conversation_anchor: get_str_opt(args, "conversation_anchor"),
            label: get_str_opt(args, "label"),
        },
    )
    .map_err(ToolError::Exec)?;

    to_value(checkpoint).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_checkpoint_restore(
    ctx: &dyn ToolCtx,
    args: &Value,
) -> Result<Value, ToolError> {
    let app = ctx.tauri_app_handle().ok_or_else(|| {
        ToolError::Exec("coding_checkpoint_restore is only available in the GUI".to_string())
    })?;
    let checkpoint_id = get_str(args, "checkpoint_id")?;
    let paths = optional_string_array(args, "paths", "coding_checkpoint_restore")?;
    let dry_run = args
        .get("dry_run")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);

    let db = app.state::<crate::chat_history::ChatHistoryDb>();
    let conn = db.0.lock().unwrap_or_else(|e| {
        log::warn!("Chat history DB mutex was poisoned during checkpoint restore: {e}");
        e.into_inner()
    });

    let result = restore_checkpoint(
        &conn,
        RestoreCodingCheckpointRequest {
            checkpoint_id,
            paths,
            dry_run,
        },
    )
    .map_err(ToolError::Exec)?;

    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_apply_patch(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let patch = get_str(args, "patch")?;
    let dry_run = args
        .get("dry_run")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);

    let request = ApplyCodingPatchRequest {
        workspace_root: workspace_root.clone(),
        patch: patch.clone(),
        dry_run,
    };

    if dry_run {
        let result = preview_coding_patch(request).map_err(ToolError::Exec)?;
        return to_value(result).map_err(|e| ToolError::Exec(e.to_string()));
    }

    let preview = preview_coding_patch(ApplyCodingPatchRequest {
        workspace_root: workspace_root.clone(),
        patch: patch.clone(),
        dry_run: true,
    })
    .map_err(ToolError::Exec)?;

    if !preview.success {
        return to_value(preview).map_err(|e| ToolError::Exec(e.to_string()));
    }

    let app = ctx.tauri_app_handle().ok_or_else(|| {
        ToolError::Exec("coding_apply_patch is only available in the GUI".to_string())
    })?;
    let paths: Vec<String> = preview.files.iter().map(|file| file.path.clone()).collect();
    let checkpoint_label = get_str_opt(args, "checkpoint_label")
        .unwrap_or_else(|| "Before coding_apply_patch".to_string());

    let checkpoint = {
        let db = app.state::<crate::chat_history::ChatHistoryDb>();
        let mut conn = db.0.lock().unwrap_or_else(|e| {
            log::warn!("Chat history DB mutex was poisoned during patch checkpoint: {e}");
            e.into_inner()
        });
        create_checkpoint(
            &mut conn,
            CreateCodingCheckpointRequest {
                workspace_root: workspace_root.clone(),
                paths,
                session_id: ctx.session_id().map(str::to_string),
                anchor_message_id: get_str_opt(args, "anchor_message_id"),
                conversation_anchor: get_str_opt(args, "conversation_anchor"),
                label: Some(checkpoint_label),
            },
        )
        .map_err(ToolError::Exec)?
    };

    let mut result = apply_coding_patch(request).map_err(|error| {
        ToolError::Exec(format!(
            "{}. A checkpoint was created before applying: {}",
            error, checkpoint.id
        ))
    })?;
    result.checkpoint_id = Some(checkpoint.id);

    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

/// Run a blocking Git operation (several `git` processes) off the async
/// runtime's worker threads, refusing to start if the turn was cancelled
/// while the step was queued.
async fn run_git_blocking<T: Send + 'static>(
    cancel: Option<tokio_util::sync::CancellationToken>,
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, ToolError> {
    run_blocking_unless_cancelled(cancel, move || operation().map_err(ToolError::Exec)).await
}

pub async fn coding_git_status(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let paths = optional_string_array(args, "paths", "coding_git_status")?;
    let result = run_git_blocking(ctx.cancel_token().cloned(), move || {
        git_status(workspace_root, paths)
    })
    .await?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_git_diff(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let paths = optional_string_array(args, "paths", "coding_git_diff")?;
    let staged = args
        .get("staged")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let max_bytes = args
        .get("max_bytes")
        .and_then(|value| value.as_u64())
        .map(|value| value as usize);
    let result = run_git_blocking(ctx.cancel_token().cloned(), move || {
        git_diff(CodingGitDiffRequest {
            workspace_root,
            paths,
            staged,
            max_bytes,
        })
    })
    .await?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_git_stage(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let paths = value_as_string_array(args, "paths").map_err(|reason| ToolError::InvalidArgs {
        tool: "coding_git_stage".to_string(),
        reason,
    })?;
    let dry_run = args
        .get("dry_run")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let result = run_git_blocking(ctx.cancel_token().cloned(), move || {
        git_stage(CodingGitStageRequest {
            workspace_root,
            paths,
            dry_run,
        })
    })
    .await?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_git_commit(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let message = get_str(args, "message")?;
    let dry_run = args
        .get("dry_run")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let result = run_git_blocking(ctx.cancel_token().cloned(), move || {
        git_commit(CodingGitCommitRequest {
            workspace_root,
            message,
            dry_run,
        })
    })
    .await?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_git_log(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let paths = optional_string_array(args, "paths", "coding_git_log")?;
    let max_count = args
        .get("max_count")
        .and_then(|value| value.as_u64())
        .map(|value| value as usize);
    let result = git_log(CodingGitLogRequest {
        workspace_root,
        paths,
        max_count,
    })
    .map_err(ToolError::Exec)?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_git_show(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let commit = get_str(args, "commit")?;
    let max_bytes = args
        .get("max_bytes")
        .and_then(|value| value.as_u64())
        .map(|value| value as usize);
    let result = git_show(CodingGitShowRequest {
        workspace_root,
        commit,
        max_bytes,
    })
    .map_err(ToolError::Exec)?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_run_checks(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let check = get_str(args, "check")?;
    let filter = get_str_opt(args, "filter");
    let timeout_secs = args.get("timeout_secs").and_then(|value| value.as_u64());
    let result = run_check(CodingRunCheckRequest {
        workspace_root,
        check,
        filter,
        timeout_secs,
    })
    .await
    .map_err(ToolError::Exec)?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_verify(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let checks =
        value_as_string_array(args, "checks").map_err(|reason| ToolError::InvalidArgs {
            tool: "coding_verify".to_string(),
            reason,
        })?;
    let continue_on_failure = args
        .get("continue_on_failure")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let timeout_secs = args.get("timeout_secs").and_then(|value| value.as_u64());
    let result = run_verify(CodingVerifyRequest {
        workspace_root,
        checks,
        continue_on_failure,
        timeout_secs,
    })
    .await
    .map_err(ToolError::Exec)?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_diagnostics(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let source = get_str(args, "source")?;
    let timeout_secs = args.get("timeout_secs").and_then(|value| value.as_u64());
    let result = run_diagnostics(CodingDiagnosticsRequest {
        workspace_root,
        source,
        timeout_secs,
    })
    .await
    .map_err(ToolError::Exec)?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

pub async fn coding_search(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let workspace_root = get_str(args, "workspace_root")?;
    let pattern = get_str(args, "pattern")?;
    let path = get_str_opt(args, "path");
    let globs = optional_string_array(args, "globs", "coding_search")?;
    let case_insensitive = args
        .get("case_insensitive")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let fixed_strings = args
        .get("fixed_strings")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let max_results = args
        .get("max_results")
        .and_then(|value| value.as_u64())
        .map(|value| value as usize);
    let timeout_secs = args.get("timeout_secs").and_then(|value| value.as_u64());
    let result = run_search(CodingSearchRequest {
        workspace_root,
        pattern,
        path,
        globs,
        case_insensitive,
        fixed_strings,
        max_results,
        timeout_secs,
    })
    .await
    .map_err(ToolError::Exec)?;
    to_value(result).map_err(|e| ToolError::Exec(e.to_string()))
}

fn optional_string_array(
    args: &Value,
    key: &str,
    tool: &str,
) -> Result<Option<Vec<String>>, ToolError> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let Some(array) = value.as_array() else {
        return Err(ToolError::InvalidArgs {
            tool: tool.to_string(),
            reason: format!("'{key}' must be an array of strings"),
        });
    };
    let mut out = Vec::new();
    for item in array {
        let Some(s) = item.as_str() else {
            return Err(ToolError::InvalidArgs {
                tool: tool.to_string(),
                reason: format!("'{key}' must contain only strings"),
            });
        };
        out.push(s.to_string());
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_core::tools::Surfaces;
    use crate::ai_core::{CredentialProvider, EventSink, RemoteBackend};
    use std::future::Future;
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;

    struct NoopSink;
    impl EventSink for NoopSink {
        fn emit_stream_chunk(&self, _stream_id: &str, _chunk: &crate::ai_stream::StreamChunk) {}
        fn emit_tool_progress(&self, _progress: &crate::ai_core::ToolProgress) {}
        fn emit_app_control(&self, _event_name: &str, _payload: &Value) {}
    }

    struct NoopCreds;
    impl CredentialProvider for NoopCreds {
        fn list_servers(&self) -> Result<Vec<crate::ai_core::ServerProfile>, String> {
            Ok(Vec::new())
        }
        fn get_credentials(
            &self,
            _server_id: &str,
        ) -> Result<crate::ai_core::ServerCredentials, String> {
            Err("noop".into())
        }
        fn get_extra_options(
            &self,
            _server_id: &str,
        ) -> Result<std::collections::HashMap<String, String>, String> {
            Ok(std::collections::HashMap::new())
        }
    }

    struct CancelCtx {
        sink: NoopSink,
        creds: NoopCreds,
        token: tokio_util::sync::CancellationToken,
    }

    #[async_trait::async_trait]
    impl ToolCtx for CancelCtx {
        fn event_sink(&self) -> &dyn EventSink {
            &self.sink
        }

        fn credentials(&self) -> &dyn CredentialProvider {
            &self.creds
        }

        async fn remote_backend(&self, _server_id: &str) -> Result<Arc<dyn RemoteBackend>, String> {
            Err("noop".into())
        }

        fn cancel_token(&self) -> Option<&tokio_util::sync::CancellationToken> {
            Some(&self.token)
        }

        fn surface(&self) -> Surfaces {
            Surfaces::GUI
        }
    }

    fn fixture_git(repo: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", crate::coding_git::NULL_DEVICE)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for var in crate::coding_git::STRIPPED_GIT_ENV_VARS {
            cmd.env_remove(var);
        }
        let out = cmd.args(args).output().expect("git fixture");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// When Stop cancels the turn while a stage or commit closure is queued
    /// behind a busy blocking pool, neither mutation may run after the pool
    /// frees: index and HEAD remain unchanged.
    #[test]
    fn a_queued_git_mutation_does_not_run_after_stop() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime");

        rt.block_on(async {
            // 1. Queued coding_git_stage
            let repo = tempfile::tempdir().expect("stage repo");
            fixture_git(repo.path(), &["init", "-q"]);
            fixture_git(repo.path(), &["config", "user.name", "Aero Test"]);
            fixture_git(repo.path(), &["config", "user.email", "aero@example.test"]);
            std::fs::write(repo.path().join("a.txt"), "init\n").expect("write a");
            fixture_git(repo.path(), &["add", "a.txt"]);
            fixture_git(repo.path(), &["commit", "-qm", "init"]);
            let head_before = fixture_git(repo.path(), &["rev-parse", "HEAD"]);
            std::fs::write(repo.path().join("b.txt"), "queued\n").expect("write b");

            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                started_tx.send(()).expect("started");
                release_rx.recv().expect("release");
            });
            started_rx.recv().expect("blocker running");

            let ctx = CancelCtx {
                sink: NoopSink,
                creds: NoopCreds,
                token: tokio_util::sync::CancellationToken::new(),
            };
            let args = serde_json::json!({
                "workspace_root": repo.path().to_string_lossy(),
                "paths": ["b.txt"],
                "dry_run": false,
            });
            let mut fut = Box::pin(coding_git_stage(&ctx, &args));
            let pending = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(fut.as_mut().poll(cx).is_pending())
            })
            .await;
            assert!(pending, "stage must queue behind busy blocking worker");

            ctx.token.cancel();
            drop(fut);
            release_tx.send(()).expect("release blocker");
            blocker.await.expect("blocker join");
            tokio::task::spawn_blocking(|| ()).await.expect("drain");

            assert!(
                fixture_git(repo.path(), &["diff", "--cached", "--name-only"]).is_empty(),
                "cancelled queued stage must leave index unchanged"
            );
            assert_eq!(
                fixture_git(repo.path(), &["rev-parse", "HEAD"]),
                head_before
            );

            // 2. Queued coding_git_commit
            fixture_git(repo.path(), &["add", "b.txt"]);
            let (started_tx2, started_rx2) = std::sync::mpsc::channel();
            let (release_tx2, release_rx2) = std::sync::mpsc::channel::<()>();
            let blocker2 = tokio::task::spawn_blocking(move || {
                started_tx2.send(()).expect("started");
                release_rx2.recv().expect("release");
            });
            started_rx2.recv().expect("blocker2 running");

            let ctx2 = CancelCtx {
                sink: NoopSink,
                creds: NoopCreds,
                token: tokio_util::sync::CancellationToken::new(),
            };
            let commit_args = serde_json::json!({
                "workspace_root": repo.path().to_string_lossy(),
                "message": "must not commit",
                "dry_run": false,
            });
            let mut fut2 = Box::pin(coding_git_commit(&ctx2, &commit_args));
            let pending2 = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(fut2.as_mut().poll(cx).is_pending())
            })
            .await;
            assert!(pending2, "commit must queue behind busy blocking worker");

            ctx2.token.cancel();
            drop(fut2);
            release_tx2.send(()).expect("release blocker2");
            blocker2.await.expect("blocker2 join");
            tokio::task::spawn_blocking(|| ()).await.expect("drain2");

            assert_eq!(
                fixture_git(repo.path(), &["rev-parse", "HEAD"]),
                head_before,
                "cancelled queued commit must leave HEAD unchanged"
            );
        });
    }
}
