//! Windows: the update must find the CLI exes of the app folder free.
//!
//! An installer cannot replace an exe that is running. `aeroftp-cli.exe` runs
//! for as long as a terminal, an AI client (`aeroftp-cli mcp`) or a mounted
//! drive uses it: the MSI then stops at "unable to automatically close", and
//! the portable update used to keep the old CLI beside the new app. This
//! check runs before any installer starts, and refuses the update. It stops
//! nothing, not even the drives this app mounted: that would cut a file copy
//! in half and leave a dead drive letter, which only the user can disconnect.

use std::future::Future;
use std::path::PathBuf;

/// What `install_windows_update` answers when the CLI runs or a drive of this
/// app is mounted. The frontend shows its own text for it
/// (`src/utils/updateInstallError.ts`).
pub const UPDATE_CLI_IN_USE: &str = "UPDATE_CLI_IN_USE";

/// Refuses the update while a drive of this app is mounted or a process holds
/// the CLI.
///
/// `holders` answers the PIDs that hold the CLI of `exe_dir`, or `None` when
/// Windows cannot tell: the update then goes on, since a failed check is no
/// reason to block it. An app folder that cannot be told counts the same. The
/// app knows its own drives without asking Windows, so they are always asked.
pub async fn refuse_while_the_cli_is_in_use<H>(
    has_drives: impl Future<Output = bool>,
    exe_dir: Option<PathBuf>,
    holders: impl FnOnce(PathBuf) -> H,
) -> Result<(), String>
where
    H: Future<Output = Option<Vec<u32>>>,
{
    if has_drives.await {
        return Err(UPDATE_CLI_IN_USE.to_string());
    }
    let held = match exe_dir {
        Some(dir) => holders(dir).await,
        None => None,
    };
    if held.is_some_and(|pids| !pids.is_empty()) {
        return Err(UPDATE_CLI_IN_USE.to_string());
    }
    Ok(())
}

#[cfg(windows)]
pub use restart_manager::cli_holders;

#[cfg(windows)]
mod restart_manager {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows::Win32::System::RestartManager::{
        RmEndSession, RmGetList, RmRegisterResources, RmStartSession, CCH_RM_SESSION_KEY,
        RM_PROCESS_INFO,
    };

    /// The CLI exes an install has beside the app.
    const CLI_EXES: [&str; 2] = ["aeroftp-cli.exe", "aeroftp-dispatch.exe"];

    /// How long Windows gets to answer before the update goes on without.
    const ANSWER_WAIT: Duration = Duration::from_secs(5);

    /// The PIDs that run a CLI exe of `exe_dir`; `None` when Windows cannot
    /// tell, or not in time.
    pub async fn cli_holders(exe_dir: PathBuf) -> Option<Vec<u32>> {
        let answer = tokio::task::spawn_blocking(move || {
            let files: Vec<PathBuf> = CLI_EXES
                .iter()
                .map(|name| exe_dir.join(name))
                .filter(|path| path.is_file())
                .collect();
            if files.is_empty() {
                return Some(Vec::new());
            }
            processes_using(&files)
        });
        let found = tokio::time::timeout(ANSWER_WAIT, answer)
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        if found.is_none() {
            log::warn!("Windows did not say whether aeroftp-cli is running: the update goes on");
        }
        found
    }

    /// Closes the Restart Manager session however the query ends.
    struct Session(u32);

    impl Drop for Session {
        fn drop(&mut self) {
            // SAFETY: the handle comes from a successful RmStartSession and is ended once.
            let _ = unsafe { RmEndSession(self.0) };
        }
    }

    /// Asks the Restart Manager, which Windows Installer asks too. It answers
    /// without administrator rights, also for files under Program Files.
    fn processes_using(files: &[PathBuf]) -> Option<Vec<u32>> {
        let wide: Vec<Vec<u16>> = files.iter().map(|path| wide(path)).collect();
        let names: Vec<PCWSTR> = wide.iter().map(|name| PCWSTR(name.as_ptr())).collect();

        let mut handle = 0u32;
        let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
        // SAFETY: `handle` is writable, and `key` has the length the call asks for, NUL included.
        if unsafe { RmStartSession(&mut handle, 0, PWSTR(key.as_mut_ptr())) } != ERROR_SUCCESS {
            return None;
        }
        let session = Session(handle);
        // SAFETY: every name is NUL-terminated and lives in `wide` past this call.
        if unsafe { RmRegisterResources(session.0, Some(&names), None, None) } != ERROR_SUCCESS {
            return None;
        }

        // A process can start between two calls, so the list may have to grow twice.
        let mut found = vec![RM_PROCESS_INFO::default(); 8];
        for _ in 0..4 {
            let mut needed = 0u32;
            let mut count = u32::try_from(found.len()).ok()?;
            let mut reasons = 0u32;
            // SAFETY: `count` is the length of `found`, and every pointer is writable.
            let answer = unsafe {
                RmGetList(
                    session.0,
                    &mut needed,
                    &mut count,
                    Some(found.as_mut_ptr()),
                    &mut reasons,
                )
            };
            if answer == ERROR_SUCCESS {
                found.truncate(count as usize);
                return Some(found.iter().map(|p| p.Process.dwProcessId).collect());
            }
            if answer != ERROR_MORE_DATA {
                return None;
            }
            found.resize(needed as usize + 4, RM_PROCESS_INFO::default());
        }
        None
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A real exe, named as the CLI and running from the app folder.
        #[tokio::test]
        async fn a_running_cli_is_found_and_a_stopped_one_is_not() {
            let dir = tempfile::tempdir().expect("temp dir");
            let cli = dir.path().join("aeroftp-cli.exe");
            let system = std::env::var_os("SystemRoot").expect("SystemRoot");
            std::fs::copy(Path::new(&system).join(r"System32\ping.exe"), &cli).expect("copy");
            assert_eq!(cli_holders(dir.path().to_path_buf()).await, Some(vec![]));

            let mut child = std::process::Command::new(&cli)
                .args(["127.0.0.1", "-n", "60"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn");
            let running = cli_holders(dir.path().to_path_buf()).await;
            child.kill().expect("kill");
            child.wait().expect("wait");
            assert_eq!(running, Some(vec![child.id()]));
            assert_eq!(cli_holders(dir.path().to_path_buf()).await, Some(vec![]));
        }

        #[tokio::test]
        async fn an_install_without_the_cli_has_no_holders() {
            let dir = tempfile::tempdir().expect("temp dir");
            assert_eq!(cli_holders(dir.path().to_path_buf()).await, Some(vec![]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    async fn check(has_drives: bool, holders: Option<Vec<u32>>) -> Result<(), String> {
        refuse_while_the_cli_is_in_use(ready(has_drives), Some("app".into()), |_| ready(holders))
            .await
    }

    /// The app folder cannot be told: a mounted drive still refuses the
    /// update, and the check that needs the folder is left out.
    #[tokio::test]
    async fn a_mounted_drive_refuses_the_update_of_an_app_in_an_unknown_folder() {
        for (has_drives, expected) in [(true, Err(UPDATE_CLI_IN_USE.to_string())), (false, Ok(()))]
        {
            let answer = refuse_while_the_cli_is_in_use(ready(has_drives), None, |_| async {
                panic!("no folder to ask about")
            });
            assert_eq!(answer.await, expected, "drive mounted: {has_drives}");
        }
    }

    #[tokio::test]
    async fn a_free_cli_lets_the_update_start() {
        assert_eq!(check(false, Some(vec![])).await, Ok(()));
    }

    #[tokio::test]
    async fn a_running_cli_refuses_the_update() {
        let refused = Err(UPDATE_CLI_IN_USE.to_string());
        assert_eq!(check(false, Some(vec![40])).await, refused);
    }

    /// Also when no process holds the CLI any more, which is what a dead drive
    /// letter looks like, and when Windows cannot tell.
    #[tokio::test]
    async fn a_mounted_drive_refuses_the_update_whatever_windows_says() {
        let refused = Err(UPDATE_CLI_IN_USE.to_string());
        for holders in [Some(vec![7]), Some(vec![]), None] {
            assert_eq!(check(true, holders).await, refused);
        }
    }

    #[tokio::test]
    async fn a_check_windows_cannot_answer_never_blocks_the_update() {
        assert_eq!(check(false, None).await, Ok(()));
    }
}
