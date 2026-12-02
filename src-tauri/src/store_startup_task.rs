// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//! Autostart for the Microsoft Store (MSIX) build via the WinRT StartupTask.
//!
//! Unpackaged builds keep using `tauri-plugin-autostart` (HKCU Run key, with
//! `--autostart` in the launch args). A packaged app cannot write a Run key it
//! is not honored from, so the Store build declares `desktop:StartupTask
//! TaskId="AeroFTPStartup"` in the manifest (src-tauri/msix/AppxManifest.xml.in)
//! and drives it through these three commands.
//!
//! Launch detection is deterministic (NAS 3765/3767, no boot-uptime heuristic):
//! from Windows 10 1809 packaged apps can call
//! `AppInstance::GetActivatedEventArgs()` once at startup, and the StartupTask
//! extension maps to `ActivationKind::StartupTask`. The answer is cached in a
//! `OnceLock` at the very top of `run()` because the API returns its arguments
//! only on the first call of the process.

use serde::Serialize;
#[cfg(windows)]
use std::sync::OnceLock;

/// TaskId declared as `desktop:StartupTask` in the MSIX manifest. Must match
/// src-tauri/msix/AppxManifest.xml.in (pinned by a test below).
#[cfg(any(windows, test))]
pub(crate) const STARTUP_TASK_ID: &str = "AeroFTPStartup";

/// `ActivationKind::StartupTask` discriminant (fixed by the WinRT API
/// contract). A plain Start-menu launch is `Launch` (0).
#[cfg(any(windows, test))]
pub(crate) const ACTIVATION_KIND_STARTUP_TASK: i32 = 1020;

/// Pure mapping from the WinRT `ActivationKind` discriminant to "was this
/// process launched by the StartupTask". Unit-tested off Windows; `Err`/unknown
/// codes mean a normal launch.
#[cfg(any(windows, test))]
pub(crate) fn activation_kind_is_startup_task(kind: i32) -> bool {
    kind == ACTIVATION_KIND_STARTUP_TASK
}

/// Cached once-per-process answer of `AppInstance::GetActivatedEventArgs`.
/// Written by [`record_activation_kind_early`] at the top of `run()`; read by
/// `is_autostart_launch` in lib.rs.
#[cfg(windows)]
static STARTUP_TASK_ACTIVATION: OnceLock<bool> = OnceLock::new();

/// Call ONCE, as early as possible in a packaged Windows process: the WinRT API
/// returns activation arguments only on the first call. Err or missing data
/// means a normal launch, never a startup-task one.
#[cfg(windows)]
pub(crate) fn record_activation_kind_early() {
    use windows::ApplicationModel::AppInstance;
    let kind = AppInstance::GetActivatedEventArgs()
        .and_then(|args| args.Kind())
        .map(|k| k.0)
        .unwrap_or(-1);
    let _ = STARTUP_TASK_ACTIVATION.set(activation_kind_is_startup_task(kind));
}

/// The cached activation answer. False when never recorded (tests, unpackaged).
#[cfg(windows)]
pub(crate) fn startup_task_activation_cached() -> bool {
    crate::windows_packaging::is_packaged()
        && STARTUP_TASK_ACTIVATION.get().copied().unwrap_or(false)
}

/// Map the WinRT `StartupTaskState` discriminant to the stable string the
/// frontend switches on. Pure: the enum values are fixed by the API contract
/// (Disabled=0, DisabledByUser=1, Enabled=2, DisabledByPolicy=3,
/// EnabledByPolicy=4).
#[cfg(any(windows, test))]
pub(crate) fn startup_task_state_name(code: i32) -> &'static str {
    match code {
        0 => "disabled",
        1 => "disabledByUser",
        2 => "enabled",
        3 => "disabledByPolicy",
        4 => "enabledByPolicy",
        _ => "unknown",
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreStartupTaskInfo {
    pub task_id: String,
    /// One of startup_task_state_name's values.
    pub state: String,
    /// False when the OS refuses to enable it (DisabledByUser / DisabledByPolicy):
    /// the API cannot override those; the user acts in Task Manager.
    pub can_enable: bool,
}

/// Resolve the manifest StartupTask. On a blocking worker: `GetAsync` returns
/// `Result<IAsyncOperation<StartupTask>>` (not a Future), so unwrap the Result
/// and block on the operation with `IAsyncOperation::get()` (Foundation).
#[cfg(windows)]
fn startup_task() -> windows::core::Result<windows::ApplicationModel::StartupTask> {
    use windows::core::HSTRING;
    let op = windows::ApplicationModel::StartupTask::GetAsync(&HSTRING::from(STARTUP_TASK_ID))?;
    op.get()
}

#[cfg(windows)]
fn info_from(
    task: &windows::ApplicationModel::StartupTask,
) -> windows::core::Result<StoreStartupTaskInfo> {
    // Propagate a State() error: an OS fault must surface as a failed
    // command, never as a synthetic state the frontend could read as
    // "disabled".
    let state = task.State()?.0;
    let name = startup_task_state_name(state);
    Ok(StoreStartupTaskInfo {
        task_id: STARTUP_TASK_ID.to_string(),
        state: name.to_string(),
        can_enable: matches!(name, "disabled" | "enabled"),
    })
}

#[tauri::command]
pub async fn store_startup_task_state() -> Result<StoreStartupTaskInfo, String> {
    #[cfg(windows)]
    {
        let task =
            tauri::async_runtime::spawn_blocking(|| startup_task().map_err(|e| e.to_string()))
                .await
                .map_err(|e| e.to_string())??;
        let info = tauri::async_runtime::spawn_blocking(move || {
            info_from(&task).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;
        Ok(info)
    }
    #[cfg(not(windows))]
    {
        Err("StartupTask is only available in the packaged Windows build".into())
    }
}

#[tauri::command]
pub async fn store_startup_task_enable() -> Result<StoreStartupTaskInfo, String> {
    #[cfg(windows)]
    {
        let task =
            tauri::async_runtime::spawn_blocking(|| startup_task().map_err(|e| e.to_string()))
                .await
                .map_err(|e| e.to_string())??;
        // RequestEnableAsync is also Result<IAsyncOperation<_>>: unwrap, then get().
        let requested = tauri::async_runtime::spawn_blocking(move || {
            task.RequestEnableAsync()
                .map_err(|e| e.to_string())?
                .get()
                .map(|s| s.0)
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;
        let name = startup_task_state_name(requested);
        Ok(StoreStartupTaskInfo {
            task_id: STARTUP_TASK_ID.to_string(),
            state: name.to_string(),
            can_enable: matches!(name, "disabled" | "enabled"),
        })
    }
    #[cfg(not(windows))]
    {
        Err("StartupTask is only available in the packaged Windows build".into())
    }
}

#[tauri::command]
pub async fn store_startup_task_disable() -> Result<(), String> {
    #[cfg(windows)]
    {
        let task =
            tauri::async_runtime::spawn_blocking(|| startup_task().map_err(|e| e.to_string()))
                .await
                .map_err(|e| e.to_string())??;
        // Disable returns Result<()>: propagate the inner error, do not drop it.
        tauri::async_runtime::spawn_blocking(move || task.Disable().map_err(|e| e.to_string()))
            .await
            .map_err(|e| e.to_string())??;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("StartupTask is only available in the packaged Windows build".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_id_is_the_manifest_value() {
        // The manifest side (src-tauri/msix/AppxManifest.xml.in, branch
        // feat/msix-package) pins the same TaskId="AeroFTPStartup" in its
        // vitest suite; here we only pin the Rust constant.
        assert_eq!(STARTUP_TASK_ID, "AeroFTPStartup");
    }

    #[test]
    fn state_names_match_the_winrt_enum() {
        assert_eq!(startup_task_state_name(0), "disabled");
        assert_eq!(startup_task_state_name(1), "disabledByUser");
        assert_eq!(startup_task_state_name(2), "enabled");
        assert_eq!(startup_task_state_name(3), "disabledByPolicy");
        assert_eq!(startup_task_state_name(4), "enabledByPolicy");
        assert_eq!(startup_task_state_name(99), "unknown");
    }

    #[test]
    fn only_activation_kind_1020_is_a_startup_task_launch() {
        // ActivationKind::StartupTask = 1020 on 1809+; Launch = 0 is a normal
        // start, and Err/unknown (-1) must never be classified as autostart.
        assert!(activation_kind_is_startup_task(
            ACTIVATION_KIND_STARTUP_TASK
        ));
        assert!(!activation_kind_is_startup_task(0));
        assert!(!activation_kind_is_startup_task(-1));
        assert!(!activation_kind_is_startup_task(1024));
    }
}
