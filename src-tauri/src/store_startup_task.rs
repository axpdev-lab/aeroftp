// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
//! Autostart for the Microsoft Store (MSIX) build via the WinRT StartupTask.
//!
//! Unpackaged builds keep using `tauri-plugin-autostart` (HKCU Run key, with
//! `--autostart` in the launch args). A packaged app cannot write a Run key it
//! is not honored from, so the Store build declares `desktop:StartupTask
//! TaskId="AeroFTPStartup"` in the manifest (src-tauri/msix/AppxManifest.xml.in)
//! and drives it through these three commands. The manifest schema has no
//! Arguments attribute before uap11 (Windows 11 22H2+), so on 1809+ the task
//! launches AeroFTP.exe with no arguments and the launch detection is the
//! heuristic in [`classify_autostart_launch`], verified on W0/W2 in phase 4.

use serde::Serialize;

/// TaskId declared as `desktop:StartupTask` in the MSIX manifest. Must match
/// src-tauri/msix/AppxManifest.xml.in (pinned by a test below).
#[cfg(any(windows, test))]
pub(crate) const STARTUP_TASK_ID: &str = "AeroFTPStartup";

/// How long after boot a launch is still considered a StartupTask launch.
/// Windows starts enabled StartupTasks right at logon; a manual cold start
/// minutes later must NOT be mistaken for one.
#[cfg(any(windows, test))]
pub(crate) const STARTUP_TASK_LAUNCH_WINDOW_MS: u64 = 90_000;

/// What kind of launch the process is, for splash / start-minimized decisions.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutostartLaunch {
    No,
    /// `--autostart` in argv: the unpackaged autostart plugin passed it.
    Arg,
    /// Packaged build launched by the StartupTask (heuristic, see above).
    StartupTask,
}

/// Pure launch classifier, unit-tested off Windows. `ms_since_boot` comes from
/// GetTickCount64 on Windows; the task state from StartupTask::GetAsync.
#[cfg(any(windows, test))]
pub(crate) fn classify_autostart_launch(
    args_flag: bool,
    packaged: bool,
    task_enabled: bool,
    ms_since_boot: u64,
) -> AutostartLaunch {
    if args_flag {
        return AutostartLaunch::Arg;
    }
    if packaged && task_enabled && ms_since_boot <= STARTUP_TASK_LAUNCH_WINDOW_MS {
        return AutostartLaunch::StartupTask;
    }
    AutostartLaunch::No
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

#[cfg(windows)]
fn startup_task() -> windows::core::Result<windows::ApplicationModel::StartupTask> {
    use windows::core::HSTRING;
    tauri::async_runtime::block_on(windows::ApplicationModel::StartupTask::GetAsync(
        &HSTRING::from(STARTUP_TASK_ID),
    ))
}

#[cfg(windows)]
fn info_from(task: &windows::ApplicationModel::StartupTask) -> StoreStartupTaskInfo {
    let state = task.State().map(|s| s.0).unwrap_or(-1);
    let name = startup_task_state_name(state);
    StoreStartupTaskInfo {
        task_id: STARTUP_TASK_ID.to_string(),
        state: name.to_string(),
        can_enable: matches!(name, "disabled" | "enabled"),
    }
}

#[tauri::command]
pub async fn store_startup_task_state() -> Result<StoreStartupTaskInfo, String> {
    #[cfg(windows)]
    {
        let task =
            tauri::async_runtime::spawn_blocking(|| startup_task().map_err(|e| e.to_string()))
                .await
                .map_err(|e| e.to_string())??;
        Ok(info_from(&task))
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
        let requested = tauri::async_runtime::spawn_blocking(move || {
            tauri::async_runtime::block_on(task.RequestEnableAsync()).map(|s| s.0)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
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
        tauri::async_runtime::spawn_blocking(move || task.Disable())
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("StartupTask is only available in the packaged Windows build".into())
    }
}

/// Live packaged-build launch detection used by `is_autostart_launch` in
/// lib.rs: packaged, the task is enabled, and the machine booted recently.
#[cfg(windows)]
pub(crate) fn packaged_startup_launch_suspected() -> bool {
    if !crate::windows_packaging::is_packaged() {
        return false;
    }
    let task_enabled = startup_task()
        .map(|t| t.State().map(|s| s.0) == Ok(2))
        .unwrap_or(false);
    let ms_since_boot = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    classify_autostart_launch(false, true, task_enabled, ms_since_boot)
        == AutostartLaunch::StartupTask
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
    fn arg_wins_over_everything() {
        assert_eq!(
            classify_autostart_launch(true, false, false, u64::MAX),
            AutostartLaunch::Arg
        );
    }

    #[test]
    fn packaged_task_launch_needs_recent_boot() {
        assert_eq!(
            classify_autostart_launch(false, true, true, STARTUP_TASK_LAUNCH_WINDOW_MS),
            AutostartLaunch::StartupTask
        );
        // a manual cold start long after boot must not be minimized
        assert_eq!(
            classify_autostart_launch(false, true, true, STARTUP_TASK_LAUNCH_WINDOW_MS + 1),
            AutostartLaunch::No
        );
        // unpackaged never classifies as StartupTask
        assert_eq!(
            classify_autostart_launch(false, false, true, 0),
            AutostartLaunch::No
        );
        // task disabled: no
        assert_eq!(
            classify_autostart_launch(false, true, false, 0),
            AutostartLaunch::No
        );
    }
}
