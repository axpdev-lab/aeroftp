//! Windows auto-update helper.
//!
//! Implements the install + restart half of the auto-updater for Windows,
//! across three install formats (MSI, NSIS .exe, portable ZIP). Contract:
//!
//!   1. Caller has downloaded the artifact and verified its Sigstore bundle.
//!   2. Caller invokes `install_with_helper(&app, format, downloaded_path)`.
//!   3. This module:
//!      - For MSI/NSIS: writes a `.cmd` helper script in `%TEMP%` that runs
//!        the silent installer, relaunches the new exe, and self-deletes.
//!      - For portable: extracts the ZIP into `%TEMP%`, copies the new app
//!        and CLI exes next to the installed ones as `*.new`, and writes a
//!        `.cmd` helper that replaces the app exe with its copy in one
//!        rename once the old process has exited, then the CLI exes, copies
//!        marker/README/LICENSE, and relaunches the new exe with
//!        `--post-update-cleanup <old-exe-path>`.
//!   4. Helper is spawned with `CREATE_NO_WINDOW | DETACHED_PROCESS`.
//!   5. AeroFTP exits cleanly. The helper waits 2s, runs the install,
//!      relaunches, and `del` self.
//!
//! On startup, `try_handle_post_update_cleanup_arg` (called from `main.rs`)
//! parses `--post-update-cleanup <path>` and, in a detached thread, deletes
//! the leftover `*.old` exe with retry-and-backoff. Used only on the
//! portable path: the helper no longer makes a `*.old`, but the one an
//! earlier version's helper left is still removed this way.

#![cfg(windows)]

use crate::portable_docs;

use rand::Rng;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Generate a random hex suffix for temp filenames. Avoids races between
/// two AeroFTP instances trying to update at the same time.
fn random_suffix() -> String {
    let n: u64 = rand::thread_rng().r#gen();
    format!("{n:016x}")
}

/// Path to the per-user temp directory for staging update helpers.
fn temp_dir() -> PathBuf {
    std::env::temp_dir()
}

/// Convert a Rust path into a quoted string for a line of a `.cmd` helper:
/// the path as it is, never expanded. Doubles any embedded `"` (rare in real
/// paths) and every `%`, which a batch file reads as one literal `%`
/// (`C:\%TEMP%\AeroFTP` names that folder, not the temp one), and wraps in
/// `"..."`. The helpers turn delayed expansion off, so `!` is literal too.
fn quote_for_cmd(path: &Path) -> String {
    let s = path
        .to_string_lossy()
        .replace('"', "\"\"")
        .replace('%', "%%");
    format!("\"{s}\"")
}

/// `path` quoted for cmd with a trailing backslash, for `if exist`: true only
/// when `path` is a folder. Measured on windows-2022: false for a file and for
/// a missing path, true for an empty folder and for one with `%` in its name.
fn quote_folder_test(path: &Path) -> String {
    let mut s = path.as_os_str().to_os_string();
    s.push("\\");
    quote_for_cmd(Path::new(&s))
}

/// The first command of every helper script, before any line with a path.
/// cmd reads each line of a batch file in the console's code page, which in
/// the new console a helper gets is the OEM one (437 or 850 on most
/// systems), and the scripts are written as UTF-8: a path outside ASCII
/// (`%TEMP%` of a user named Müller) would be read as other characters, so
/// another file. 65001 is UTF-8, and it applies from the next line on.
const UTF8_CODE_PAGE: &str = "chcp 65001 >nul";

/// Install-format dispatch. The `install_with_helper` entrypoint takes the
/// format as a string from the existing updater code; we centralise the
/// parsing here.
#[derive(Debug, Clone, Copy)]
enum InstallFormat {
    Msi,
    Nsis,
    Portable,
}

impl InstallFormat {
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "msi" => Ok(Self::Msi),
            "exe" => Ok(Self::Nsis),
            "portable" => Ok(Self::Portable),
            other => Err(format!("Unsupported Windows install format: {other}")),
        }
    }
}

/// Write a `.cmd` helper script to `%TEMP%\aeroftp-update-<rand>.cmd`,
/// spawn it detached, and return so the caller can exit. The helper handles
/// the rest of the upgrade.
///
/// `downloaded_path` for MSI/NSIS points at the installer artifact; for
/// portable it points at the downloaded ZIP, which this function extracts
/// into a sibling temp directory before scripting the swap.
pub fn install_with_helper(
    app: &tauri::AppHandle,
    format: &str,
    downloaded_path: &Path,
) -> Result<(), String> {
    let format = InstallFormat::from_str(format)?;

    if !downloaded_path.exists() {
        return Err(format!(
            "Downloaded file not found: {}",
            downloaded_path.display()
        ));
    }

    let exe_path =
        std::env::current_exe().map_err(|e| format!("Cannot resolve current exe path: {e}"))?;

    let (script, mut portable) = match format {
        InstallFormat::Msi => (write_msi_helper(downloaded_path, &exe_path)?, None),
        InstallFormat::Nsis => (write_nsis_helper(downloaded_path, &exe_path)?, None),
        InstallFormat::Portable => {
            let log_file = crate::portable::app_log_file();
            let prepared =
                prepare_portable(downloaded_path, &exe_path, &temp_dir(), log_file.as_deref())?;
            (prepared.script.clone(), Some(prepared))
        }
    };

    log::info!(
        "Spawning Windows update helper: {} (format={:?})",
        script.display(),
        format
    );

    // Release the Rust-side installation handoff lock right before spawning
    // `cmd.exe` so the helper script immediately acquires handle 9 on the same
    // installation-scoped `.aeroftp-update.lock` around `:run_swap` and closes
    // it before relaunching `AeroFTP.exe`.
    if let Some(prepared) = portable.as_mut() {
        prepared.release_handoff_lock();
    }

    let mut helper = match spawn_detached(&script) {
        Ok(helper) => helper,
        Err(e) => {
            if let Some(prepared) = &portable {
                prepared.discard(&exe_path, downloaded_path);
            }
            return Err(e);
        }
    };
    if let Some(prepared) = portable.as_mut() {
        if let Err(e) = prepared.handoff.transfer_to(helper.id()) {
            let _ = helper.kill();
            let _ = helper.wait();
            prepared.discard(&exe_path, downloaded_path);
            return Err(format!("Failed to record the helper handoff owner: {e}"));
        }
        // The lock was released for the helper to take, and another attempt
        // can take it first: then the helper stops and never relaunches. The
        // app reports the restart and exits only once the helper says it
        // holds the lock and takes this process's answer, so a refused
        // update leaves the window open, and a helper that gets no answer
        // never swaps.
        match await_helper_acceptance(
            &mut helper,
            &prepared.ack,
            &prepared.decision,
            HELPER_ACCEPT_WAIT,
        ) {
            HelperAcceptance::Accepted => prepared.persist_handoff(),
            outcome @ (HelperAcceptance::Busy | HelperAcceptance::Stopped) => {
                // The helper's terminal block removes the attempt; this is the
                // same cleanup for a helper that ended before reaching it.
                prepared.discard(&exe_path, downloaded_path);
                return Err(if outcome == HelperAcceptance::Busy {
                    "Another portable update took this installation first: this update was not applied"
                        .to_string()
                } else {
                    "The update helper stopped before it confirmed the update: this update was not applied"
                        .to_string()
                });
            }
            HelperAcceptance::Undecided => {
                // Still running, so it owns the handoff. Without this
                // process's answer it never swaps: it takes its confirmation
                // back and removes the attempt.
                prepared.persist_handoff();
                return Err(format!(
                    "The update helper did not confirm within {} seconds: this update was not applied",
                    HELPER_ACCEPT_WAIT.as_secs()
                ));
            }
        }
    }

    // Notify frontend before we drop the AppHandle. Same phase emitted by
    // the Linux paths so the UI state machine stays uniform.
    let _ = tauri::Emitter::emit(app, "update_install_phase", "restart");

    Ok(())
}

/// How long the app waits for the portable helper to confirm it holds the
/// installation lock. The confirmation is the first thing the helper does
/// under the lock, before its first pause.
const HELPER_ACCEPT_WAIT: Duration = Duration::from_secs(15);

/// How many seconds (one `ping` each) the helper waits for the app's answer
/// before it takes its confirmation back. It starts once the helper confirms,
/// which can be before the app starts waiting: the app first records the
/// helper as the handoff owner, which waits up to 10 seconds for the batch
/// lock. 10 + 15, and a margin: a helper never gives up while the app may
/// still answer in time.
const HELPER_ANSWER_TRIES: u32 = 30;

/// The helper's exit code when it could not take the installation lock.
const HELPER_EXIT_BUSY: i32 = 2;

/// What the portable helper answered after its spawn.
#[derive(Debug, PartialEq, Eq)]
enum HelperAcceptance {
    /// It holds the installation lock, took this process's answer, and
    /// waits for this process to exit.
    Accepted,
    /// It ended without the installation lock: another attempt holds it.
    Busy,
    /// It ended without confirming, for another reason (its confirmation
    /// could not be written, the staged exe is missing).
    Stopped,
    /// Neither within the wait.
    Undecided,
}

/// Waits for the helper's confirmation file `ack`, or for its exit, and
/// answers a confirmation (`answer_helper`). The exit code tells a helper
/// that could not take the lock from one that stopped for another reason.
fn await_helper_acceptance(
    helper: &mut std::process::Child,
    ack: &Path,
    decision: &Path,
    wait: Duration,
) -> HelperAcceptance {
    let deadline = std::time::Instant::now() + wait;
    loop {
        if ack.is_file() && answer_helper(ack, decision) {
            return HelperAcceptance::Accepted;
        }
        if let Ok(Some(status)) = helper.try_wait() {
            return if status.code() == Some(HELPER_EXIT_BUSY) {
                HelperAcceptance::Busy
            } else {
                HelperAcceptance::Stopped
            };
        }
        if std::time::Instant::now() >= deadline {
            return HelperAcceptance::Undecided;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The app's answer to a helper that confirmed: the folder `decision`,
/// which the helper too creates, without waiting any more, when it takes its
/// confirmation back. Only one of the two creations succeeds, so the helper
/// swaps exactly when this returns true. The helper removes the folder at
/// its end only after its confirmation, so a confirmation still there after
/// this creation means the helper waits for this answer; without it the
/// folder is removed again and the answer is not given.
fn answer_helper(ack: &Path, decision: &Path) -> bool {
    if std::fs::create_dir(decision).is_err() {
        return false;
    }
    if ack.is_file() {
        return true;
    }
    let _ = std::fs::remove_dir(decision);
    false
}

/// The confirmation file of the helper of attempt `attempt_id` in `work_dir`.
fn helper_ack_path(work_dir: &Path, attempt_id: &str) -> PathBuf {
    work_dir.join(format!("aeroftp-update-{attempt_id}.ack"))
}

/// The folder that decides whether the helper of attempt `attempt_id` swaps:
/// created by the app, it does; created by the helper, it does not.
fn helper_decision_path(work_dir: &Path, attempt_id: &str) -> PathBuf {
    work_dir.join(format!("aeroftp-update-{attempt_id}.decision"))
}

/// MSI helper: silent upgrade with progress UI, relaunch.
///
/// `/qb` (basic UI) is the recommended setting for app-driven upgrades:
/// the user sees the progress dialog so they know something is happening,
/// but no input is required. `/norestart` + `REBOOT=ReallySuppress`
/// blocks the OS reboot Windows Installer can request.
fn write_msi_helper(msi_path: &Path, exe_path: &Path) -> Result<PathBuf, String> {
    let script_path = temp_dir().join(format!("aeroftp-update-{}.cmd", random_suffix()));

    let body = format!(
        r#"@echo off
setlocal disabledelayedexpansion
{code_page}
rem AeroFTP MSI auto-update helper. Self-deletes on completion.

rem Wait for the parent AeroFTP process to release file locks.
ping 127.0.0.1 -n 3 >nul

rem Run the MSI silently with basic UI (progress dialog, no prompts).
msiexec.exe /i {msi} /qb /norestart REBOOT=ReallySuppress

if errorlevel 1 (
    rem Install failed: leave the helper visible in TEMP for diagnosis
    rem and skip the restart.
    exit /b %errorlevel%
)

rem Relaunch the new AeroFTP. msiexec installs over the existing path,
rem so the same exe location is now updated.
start "" {exe}

rem Self-delete the helper script.
del /F /Q "%~f0"
endlocal
"#,
        code_page = UTF8_CODE_PAGE,
        msi = quote_for_cmd(msi_path),
        exe = quote_for_cmd(exe_path),
    );

    std::fs::write(&script_path, body)
        .map_err(|e| format!("Failed to write MSI helper script: {e}"))?;
    Ok(script_path)
}

/// NSIS helper: silent install, relaunch.
///
/// Tauri's NSIS template + our `installer/hooks.nsh` already handle silent
/// mode correctly (`IfSilent` skips data-cleanup prompts). `/S` is the
/// stock silent flag.
fn write_nsis_helper(setup_path: &Path, exe_path: &Path) -> Result<PathBuf, String> {
    let script_path = temp_dir().join(format!("aeroftp-update-{}.cmd", random_suffix()));
    std::fs::write(&script_path, nsis_helper_script(setup_path, exe_path))
        .map_err(|e| format!("Failed to write NSIS helper script: {e}"))?;
    Ok(script_path)
}

fn nsis_helper_script(setup_path: &Path, exe_path: &Path) -> String {
    format!(
        r#"@echo off
setlocal disabledelayedexpansion
{code_page}
rem AeroFTP NSIS auto-update helper. Self-deletes on completion.

ping 127.0.0.1 -n 3 >nul

rem /S = silent. NSIS hooks (PATH, .aerovault assoc, VC++ runtime) still run.
{setup} /S

if errorlevel 1 (
    exit /b %errorlevel%
)

rem Relaunch from the same install location (NSIS overwrites in place).
start "" {exe}

del /F /Q "%~f0"
endlocal
"#,
        code_page = UTF8_CODE_PAGE,
        setup = quote_for_cmd(setup_path),
        exe = quote_for_cmd(exe_path),
    )
}

/// Staged portable artifact: paths to the new exe + ancillary files
/// extracted from the downloaded ZIP, plus the stage dir itself so the
/// cmd helper can wipe it after the swap (issue #176).
struct StagedPortable {
    new_exe: PathBuf,
    new_marker: Option<PathBuf>,
    new_readme: Option<PathBuf>,
    new_license: Option<PathBuf>,
    new_notices: Option<PathBuf>,
    stage_dir: PathBuf,
}

/// Extract the portable ZIP into `<work_dir>\aeroftp-update-stage-<rand>\`
/// (`%TEMP%` in production) and locate the inner files. The CI ZIP layout
/// is flat:
///   AeroFTP.exe
///   aeroftp-app.exe
///   aeroftp-cli.exe
///   aeroftp-dispatch.exe
///   portable.marker
///   README.txt
///   LICENSE.txt
///   THIRD-PARTY-NOTICES.md
///
/// `app_exe_name` is the file name of the running exe: the new app exe is
/// the entry with that name. Any failure removes the stage dir.
fn stage_portable_artifact(
    zip_path: &Path,
    app_exe_name: &OsStr,
    work_dir: &Path,
) -> Result<StagedPortable, String> {
    let stage_dir = work_dir.join(format!("aeroftp-update-stage-{}", random_suffix()));
    let staged = extract_portable(zip_path, app_exe_name, &stage_dir);
    if staged.is_err() {
        let _ = std::fs::remove_dir_all(&stage_dir);
    }
    staged
}

fn extract_portable(
    zip_path: &Path,
    app_exe_name: &OsStr,
    stage_dir: &Path,
) -> Result<StagedPortable, String> {
    let stage_dir = stage_dir.to_path_buf();
    std::fs::create_dir_all(&stage_dir).map_err(|e| format!("Failed to create stage dir: {e}"))?;

    let file =
        std::fs::File::open(zip_path).map_err(|e| format!("Failed to open portable ZIP: {e}"))?;
    let mut zip =
        zip::ZipArchive::new(file).map_err(|e| format!("Failed to read portable ZIP: {e}"))?;

    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| format!("Failed to read ZIP entry {i}: {e}"))?;

        // Defensive: reject path traversal in the ZIP. The portable ZIP we
        // ship has flat entries only — anything with `..` or absolute paths
        // is a tampered artifact.
        let name = entry
            .name()
            .map_err(|e| format!("Failed to read ZIP entry {i} name: {e}"))?
            .into_owned();
        if name.contains("..") || name.starts_with('/') || name.starts_with('\\') {
            return Err(format!("ZIP entry rejects traversal: {name}"));
        }

        let target = stage_dir.join(&name);
        if entry.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| format!("Failed to create dir from ZIP: {e}"))?;
            continue;
        }

        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create parent dir: {e}"))?;
        }
        let mut out = std::fs::File::create(&target)
            .map_err(|e| format!("Failed to create staged file: {e}"))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|e| format!("Failed to extract ZIP entry: {e}"))?;
    }

    // Locate the app exe at the top of the stage directory by name. The ZIP
    // also holds the CLI exes, and taking the first `.exe` took
    // `aeroftp-cli.exe`, which NTFS lists before `AeroFTP.exe`.
    let new_exe = find_exe_named(&stage_dir, app_exe_name)?;

    let pick_optional = |name: &str| -> Option<PathBuf> {
        let p = stage_dir.join(name);
        p.is_file().then_some(p)
    };

    Ok(StagedPortable {
        new_exe,
        new_marker: pick_optional("portable.marker"),
        new_readme: pick_optional("README.txt"),
        new_license: pick_optional("LICENSE.txt"),
        new_notices: pick_optional("THIRD-PARTY-NOTICES.md"),
        stage_dir,
    })
}

/// The file in `dir` named `name`, compared without case as Windows does.
fn find_exe_named(dir: &Path, name: &OsStr) -> Result<PathBuf, String> {
    let wanted = name.to_string_lossy();
    for entry in std::fs::read_dir(dir)
        .map_err(|e| format!("Failed to read stage dir: {e}"))?
        .flatten()
    {
        let path = entry.path();
        if path.is_file()
            && entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(&wanted)
        {
            return Ok(path);
        }
    }
    Err(format!("The portable update has no {wanted}"))
}

/// The CLI exes the portable ZIP ships next to the app (#340).
const PORTABLE_CLI_EXES: &[&str] = &["aeroftp-cli.exe", "aeroftp-dispatch.exe"];

/// The app exe and its copy in the portable ZIP. The copy has a name NTFS
/// lists before `aeroftp-cli.exe`, so the updater of 4.0.8 to 4.2.4, which
/// took the first `.exe` of the ZIP, installs the app and not the CLI. It
/// can go once updates from those versions no longer matter.
const PORTABLE_APP_EXES: &[&str] = &["AeroFTP.exe", "aeroftp-app.exe"];

/// The exes the helper replaces after the running one: the CLI exes, and the
/// other copy of the app when a folder extracted by hand has it, so it does
/// not stay behind at an old version.
fn companion_exes(current_exe: &Path) -> Vec<&'static str> {
    let running = current_exe
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let exe_dir = current_exe.parent();
    let mut names = PORTABLE_CLI_EXES.to_vec();
    for &app in PORTABLE_APP_EXES {
        let installed = exe_dir.is_some_and(|dir| dir.join(app).is_file());
        if installed && !running.eq_ignore_ascii_case(app) {
            names.push(app);
        }
    }
    names
}

/// Bounded wait for `discard_staged` when helper creation or launch fails
/// after publication: prevents an unresponsive lock holder from stalling
/// cleanup of independent artifacts or returning the original error to the UI.
const DISCARD_LOCK_WAIT: Duration = Duration::from_secs(2);

/// Installation-scoped exclusive update handoff lock path inside `exe_dir`
/// (independent of `TMP`/`%TEMP%` so processes with different temp directories
/// targeting the same portable installation serialize on the same file).
const UPDATE_HANDOFF_LOCK_FILE: &str = ".aeroftp-update.lock";

fn update_handoff_lock_path(exe_dir: &Path) -> PathBuf {
    exe_dir.join(UPDATE_HANDOFF_LOCK_FILE)
}

/// Acquires the exclusive installation-wide update handoff lock (`share_mode(0)`).
/// Held during `stage_update_with` / `prepare_portable` so concurrent update
/// attempts (even from processes with different `TMP` directories) cannot write
/// sidecars or stage/retire documents while another update is preparing or while
/// a helper's `:run_swap` holds the same file open. The lock entry is persistent:
/// opening it never takes ownership of, or deletes, a pre-existing user file.
fn acquire_update_handoff_lock(exe_dir: &Path) -> Result<std::fs::File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let path = update_handoff_lock_path(exe_dir);
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(&path)
        .map_err(|e| {
            if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) {
                "Another portable update is already in progress for this installation".to_string()
            } else {
                format!("Failed to acquire portable update lock: {e}")
            }
        })
}

#[derive(Debug)]
struct StagedUpdate {
    cli: Vec<&'static str>,
    attempt_id: String,
    docs_key: Option<String>,
    update_lock: std::fs::File,
    handoff: portable_docs::UpdateHandoffReservation,
}

#[cfg(test)]
impl StagedUpdate {
    fn persist_handoff(&mut self) {
        self.handoff.persist();
    }

    fn interrupt_handoff(&mut self) {
        self.handoff.transfer_to(u32::MAX).expect("dead owner");
        self.handoff.persist();
    }
}

/// Stages every exe of the update next to the one it replaces: the app exe
/// and each of `companion_exes` the ZIP holds, using attempt-scoped sidecar
/// paths and an installation-wide handoff lock so a concurrent attempt cannot
/// overwrite a waiting helper's exe or retire its staged documents.
/// Staging touches none of the installed exes. Any failure removes what was
/// staged and stops the update, so it installs the exes of one version or
/// none. Returns the staged companions, the attempt identifier, the token of
/// the documents batch staged (None without documents), and the held handoff
/// lock to transfer to the helper.
#[cfg(test)]
fn stage_update(staged: &StagedPortable, current_exe: &Path) -> Result<StagedUpdate, String> {
    stage_update_with(staged, current_exe, &random_suffix(), None)
}

fn stage_update_with(
    staged: &StagedPortable,
    current_exe: &Path,
    attempt_id: &str,
    #[cfg_attr(not(test), allow(unused_variables))] doc_wait: Option<Duration>,
) -> Result<StagedUpdate, String> {
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| "Cannot resolve current exe parent dir".to_string())?;
    let update_lock = acquire_update_handoff_lock(exe_dir)?;
    let handoff = portable_docs::reserve_update_handoff(exe_dir, attempt_id)
        .map_err(|e| format!("Failed to reserve portable update handoff: {e}"))?;
    stage_beside(&staged.new_exe, current_exe, attempt_id)?;
    let mut cli = Vec::new();
    for name in companion_exes(current_exe) {
        let source = staged.stage_dir.join(name);
        if !source.is_file() {
            continue;
        }
        if let Err(e) = stage_beside(&source, &exe_dir.join(name), attempt_id) {
            // No batch of this update is staged yet: a next batch there is
            // an earlier update's, whose exe may be the one running.
            discard_staged(current_exe, attempt_id, &cli, None);
            return Err(format!("{name}: {e}"));
        }
        cli.push(name);
    }
    // The documents go with the exes: the helper deletes the extracted
    // update after the swap, so a batch that cannot be staged would leave
    // the new exe with the old documents and nothing to install them from.
    // The update stops before the swap instead, and everything stays.
    let docs: Vec<(&Path, &'static str)> = [
        (&staged.new_marker, portable_docs::DOCS[0]),
        (&staged.new_readme, portable_docs::DOCS[1]),
        (&staged.new_license, portable_docs::DOCS[2]),
        (&staged.new_notices, portable_docs::DOCS[3]),
    ]
    .into_iter()
    .filter_map(|(src, name)| src.as_deref().map(|src| (src, name)))
    .collect();
    #[cfg(test)]
    let staged_docs = match doc_wait {
        Some(wait) => portable_docs::stage_pending_docs_within(
            exe_dir,
            &staged.new_exe,
            &docs,
            attempt_id,
            Some(wait),
        ),
        None => portable_docs::stage_pending_docs(exe_dir, &staged.new_exe, &docs, attempt_id),
    };
    #[cfg(not(test))]
    let staged_docs =
        portable_docs::stage_pending_docs(exe_dir, &staged.new_exe, &docs, attempt_id);
    match staged_docs {
        Ok(docs_key) => Ok(StagedUpdate {
            cli,
            attempt_id: attempt_id.to_string(),
            docs_key,
            update_lock,
            handoff,
        }),
        Err(e) => {
            // The staging published nothing: it removed its own leftovers.
            discard_staged(current_exe, attempt_id, &cli, None);
            Err(format!(
                "{e}; the update is not applied, the installed exe and documents stay as they are"
            ))
        }
    }
}

/// Removes the attempt-scoped copies `stage_update` put next to the installed
/// exes, and bounds the wait to discard the next batch when it is the one this
/// attempt staged (`docs_key`): a stalled lock holder cannot hang failure
/// cleanup or block returning the original error to the UI.
fn discard_staged(current_exe: &Path, attempt_id: &str, cli: &[&str], docs_key: Option<&str>) {
    let _ = discard_staged_within(
        current_exe,
        attempt_id,
        cli,
        docs_key,
        Some(DISCARD_LOCK_WAIT),
    );
}

fn discard_staged_within(
    current_exe: &Path,
    attempt_id: &str,
    cli: &[&str],
    docs_key: Option<&str>,
    wait: Option<Duration>,
) -> bool {
    let _ = std::fs::remove_file(beside_path(current_exe, attempt_id));
    if let Some(exe_dir) = current_exe.parent() {
        for name in cli {
            let _ = std::fs::remove_file(beside_path(&exe_dir.join(name), attempt_id));
        }
        if let Some(key) = docs_key {
            return portable_docs::discard_pending_docs_within(exe_dir, key, wait);
        }
    }
    true
}

/// Where the new exe waits next to the running one until this attempt's helper
/// puts it in place: same folder (same volume, so the final swap is a rename)
/// and scoped to `attempt_id` so a concurrent attempt cannot overwrite a
/// waiting helper's exe.
fn beside_path(current_exe: &Path, attempt_id: &str) -> PathBuf {
    let mut name = current_exe.as_os_str().to_os_string();
    name.push(format!(".{attempt_id}.new"));
    PathBuf::from(name)
}

/// Copies the new exe from the stage dir to `beside_path(current_exe, attempt_id)`,
/// flushes it and checks that every byte arrived. The stage dir is in
/// `%TEMP%`, possibly on another volume, where a move is a copy: done by the
/// helper over the launch path, a stop halfway left a partial exe there, or
/// none. Done here, the exe at the launch path is not touched at all.
///
/// The staged name is scoped to `attempt_id` and sits in the exe's folder.
/// Any pre-existing entry at that exact path is removed, and the copy goes
/// only into a file this call creates. Any failure removes the staged copy.
fn stage_beside(new_exe: &Path, current_exe: &Path, attempt_id: &str) -> Result<PathBuf, String> {
    let staged = beside_path(current_exe, attempt_id);
    let copied = (|| {
        match std::fs::remove_file(&staged) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Failed to clear a stale staged exe: {e}")),
        }
        let mut source =
            std::fs::File::open(new_exe).map_err(|e| format!("Failed to read the new exe: {e}"))?;
        let expected = source
            .metadata()
            .map_err(|e| format!("Failed to read the new exe: {e}"))?
            .len();
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .map_err(|e| format!("Failed to stage the new exe: {e}"))?;
        std::io::copy(&mut source, &mut out)
            .map_err(|e| format!("Failed to stage the new exe: {e}"))?;
        out.sync_all()
            .map_err(|e| format!("Failed to flush the staged exe: {e}"))?;
        let written = out
            .metadata()
            .map_err(|e| format!("Failed to check the staged exe: {e}"))?
            .len();
        if written != expected {
            return Err(format!(
                "Staged exe is {written} bytes, the update has {expected}"
            ));
        }
        Ok(())
    })();
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    Ok(staged)
}

/// Tries the helper gives a staged CLI exe. The app exe gets 30, because it
/// waits for the old process to exit, which takes seconds. A CLI exe still in
/// use is a mount or a sync that will not end in that time, and every try
/// delays the relaunch by a second.
const CLI_ATTEMPTS: u32 = 5;

/// The signature sidecar the download leaves next to the ZIP.
fn sigstore_sidecar(downloaded_zip: &Path) -> PathBuf {
    downloaded_zip.with_file_name(format!(
        "{}.sigstore.json",
        downloaded_zip
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
    ))
}

/// Removes the downloaded ZIP and its signature sidecar.
fn discard_download(downloaded_zip: &Path) {
    let _ = std::fs::remove_file(downloaded_zip);
    let _ = std::fs::remove_file(sigstore_sidecar(downloaded_zip));
}

/// What `prepare_portable` leaves for the helper: its script, the stage dir
/// and the companions staged next to the installed exes.
struct PreparedPortable {
    script: PathBuf,
    stage_dir: PathBuf,
    cli: Vec<&'static str>,
    attempt_id: String,
    /// The per-attempt token of the documents batch this update staged.
    docs_key: Option<String>,
    /// Exclusive installation handoff lock held until released for helper spawn
    /// or dropped after failure cleanup.
    update_lock: Option<std::fs::File>,
    handoff: portable_docs::UpdateHandoffReservation,
    /// The file the helper writes once it holds the installation lock.
    ack: PathBuf,
    /// The folder that answers it (`answer_helper`).
    decision: PathBuf,
}

impl PreparedPortable {
    fn release_handoff_lock(&mut self) {
        self.update_lock.take();
    }
    fn persist_handoff(&mut self) {
        self.handoff.persist();
    }
    /// The helper was not launched: removes everything the update left, as
    /// a failure inside `prepare_portable` does. Uses a bounded wait on the
    /// document lock so independent cleanup always finishes promptly.
    fn discard(&self, current_exe: &Path, downloaded_zip: &Path) {
        self.discard_within(current_exe, downloaded_zip, Some(DISCARD_LOCK_WAIT));
    }

    fn discard_within(
        &self,
        current_exe: &Path,
        downloaded_zip: &Path,
        wait: Option<Duration>,
    ) -> bool {
        let docs_cleaned = discard_staged_within(
            current_exe,
            &self.attempt_id,
            &self.cli,
            self.docs_key.as_deref(),
            wait,
        );
        let _ = std::fs::remove_dir_all(&self.stage_dir);
        let _ = std::fs::remove_file(&self.script);
        if self.ack.is_file() {
            let _ = std::fs::remove_file(&self.ack);
        }
        let _ = std::fs::remove_dir(&self.decision);
        discard_download(downloaded_zip);
        docs_cleaned
    }
}

/// Stages the portable update and writes its helper, both in `work_dir`
/// (`%TEMP%` in production). Any failure removes what the update left
/// behind (the staged copies next to the installed exes, the stage dir, and
/// the downloaded ZIP with its signature sidecar), so a failed update leaves
/// no trace either (issue #176).
fn prepare_portable(
    downloaded_zip: &Path,
    current_exe: &Path,
    work_dir: &Path,
    log_file: Option<&Path>,
) -> Result<PreparedPortable, String> {
    prepare_portable_with(
        downloaded_zip,
        current_exe,
        work_dir,
        log_file,
        &random_suffix(),
    )
}

fn prepare_portable_with(
    downloaded_zip: &Path,
    current_exe: &Path,
    work_dir: &Path,
    log_file: Option<&Path>,
    attempt_id: &str,
) -> Result<PreparedPortable, String> {
    let fail = |stage_dir: Option<&Path>, e: String| {
        if let Some(dir) = stage_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        discard_download(downloaded_zip);
        Err(e)
    };
    let Some(app_exe_name) = current_exe.file_name() else {
        return fail(None, "Cannot resolve current exe file name".to_string());
    };
    let staged = match stage_portable_artifact(downloaded_zip, app_exe_name, work_dir) {
        Ok(staged) => staged,
        Err(e) => return fail(None, e),
    };
    let staged_update = match stage_update_with(&staged, current_exe, attempt_id, None) {
        Ok(staged_update) => staged_update,
        Err(e) => return fail(Some(&staged.stage_dir), e),
    };
    match write_portable_helper(
        &staged,
        current_exe,
        &staged_update.attempt_id,
        &staged_update.cli,
        staged_update.docs_key.as_deref(),
        log_file,
        downloaded_zip,
        work_dir,
    ) {
        Ok(script) => Ok(PreparedPortable {
            script,
            stage_dir: staged.stage_dir,
            cli: staged_update.cli,
            ack: helper_ack_path(work_dir, &staged_update.attempt_id),
            decision: helper_decision_path(work_dir, &staged_update.attempt_id),
            attempt_id: staged_update.attempt_id,
            docs_key: staged_update.docs_key,
            update_lock: Some(staged_update.update_lock),
            handoff: staged_update.handoff,
        }),
        Err(e) => {
            discard_staged(
                current_exe,
                &staged_update.attempt_id,
                &staged_update.cli,
                staged_update.docs_key.as_deref(),
            );
            fail(Some(&staged.stage_dir), e)
        }
    }
}

/// Portable helper: replace the exe with the copy `stage_update` put next to
/// it, then the CLI exes the same way, copy marker and ancillary files,
/// relaunch with --post-update-cleanup, and wipe the staged ZIP + extraction
/// dir so nothing leaks into Downloads/TEMP after the swap (issue #176:
/// portable contract is "no-trace").
#[allow(clippy::too_many_arguments)]
fn write_portable_helper(
    staged: &StagedPortable,
    current_exe: &Path,
    attempt_id: &str,
    cli: &[&str],
    docs_key: Option<&str>,
    log_file: Option<&Path>,
    downloaded_zip: &Path,
    work_dir: &Path,
) -> Result<PathBuf, String> {
    let script_path = work_dir.join(format!("aeroftp-update-{}.cmd", random_suffix()));
    let body = portable_helper_script(
        staged,
        current_exe,
        attempt_id,
        cli,
        docs_key,
        log_file,
        downloaded_zip,
        work_dir,
    )?;
    std::fs::write(&script_path, body)
        .map_err(|e| format!("Failed to write portable helper script: {e}"))?;
    Ok(script_path)
}

#[allow(clippy::too_many_arguments)]
fn portable_helper_script(
    staged: &StagedPortable,
    current_exe: &Path,
    attempt_id: &str,
    cli: &[&str],
    docs_key: Option<&str>,
    log_file: Option<&Path>,
    downloaded_zip: &Path,
    work_dir: &Path,
) -> Result<String, String> {
    if attempt_id.is_empty() || !attempt_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(format!("Invalid portable attempt id: {attempt_id:?}"));
    }
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| "Cannot resolve current exe parent dir".to_string())?;
    let old_exe = current_exe.with_extension("exe.old");

    // A staged copy is the file staging wrote. A folder at its name is not
    // ours: `del` would delete the files in it and `move /Y` would put it in
    // place of the installed exe (both measured on windows-2022), so every
    // command on a staged copy first checks that it is not a folder. Check
    // and command are two steps, and cmd has no file-only form of either (a
    // wildcard pattern measured: `del /A:-D` spares the folder but deletes a
    // sibling the pattern matches). A process that puts a folder there between
    // the two needs write access to this folder, which already lets it delete
    // those files or the exe itself: the window gives it nothing.
    let del_staged = |path: &Path| {
        format!(
            "if not exist {} del /F /Q {} >nul 2>&1\n",
            quote_folder_test(path),
            quote_for_cmd(path)
        )
    };
    // Every staged copy goes when the app exe cannot be replaced: then the
    // installed exes all stay as they were.
    let mut discard_block = del_staged(&beside_path(current_exe, attempt_id));
    // A file held open without write sharing refuses the replace. The log
    // line is in a group that swallows cmd's error when the log itself is
    // held, and the helper goes on with its exit code unchanged.
    const IN_USE: &str = "is in use, kept the installed one";
    const NOT_A_FILE: &str = "update copy is not a file, kept the installed one";
    let warn_line = |name: &str, outcome: &str| {
        match log_file {
        Some(log) => format!(
            "if exist {dir} ((echo [windows_update_helper][WARN] portable update: {name} {outcome})>>{log}) 2>nul\n",
            dir = quote_for_cmd(log.parent().unwrap_or(exe_dir)),
            log = quote_for_cmd(log),
        ),
        None => String::new(),
    }
    };

    // Each CLI exe is replaced only after the app exe, so a failed app swap
    // leaves all three at the installed version. One still in use keeps the
    // installed exe, and the app log says so; so does one whose staged copy
    // is not a file.
    let mut cli_block = String::new();
    for (i, &name) in cli.iter().enumerate() {
        let target = exe_dir.join(name);
        let staged_copy = beside_path(&target, attempt_id);
        let new = quote_for_cmd(&staged_copy);
        let del_new = del_staged(&staged_copy);
        discard_block.push_str(&del_new);
        let log_line = warn_line(name, IN_USE);
        let not_a_file_line = warn_line(name, NOT_A_FILE);
        cli_block.push_str(&format!(
            r#"set RETRY=0
:cli_{i}
if exist {new_folder} goto cli_{i}_not_a_file
move /Y {new} {target} >nul 2>&1
if not errorlevel 1 goto cli_{i}_done
set /a RETRY+=1
if %RETRY% GEQ {CLI_ATTEMPTS} goto cli_{i}_busy
ping 127.0.0.1 -n 2 >nul
goto cli_{i}
:cli_{i}_not_a_file
{not_a_file_line}goto cli_{i}_done
:cli_{i}_busy
{del_new}{log_line}:cli_{i}_done
"#,
            new_folder = quote_folder_test(&staged_copy),
            target = quote_for_cmd(&target),
        ));
    }

    // The marker, README, LICENSE and notices are not copied here: the old
    // app staged them beside the exes as the next batch (`portable_docs`),
    // and the new app installs them at its start. On a failed swap, the old
    // app is still at `current_exe`, so cleanup is delegated back to it via
    // `--discard-pending-docs <key>`, which acquires the same batch mutex,
    // verifies `exe.key` under that lock, removes only the files staged for
    // this attempt, and restores any set-aside batch. An update without
    // documents stages no batch and emits no cleanup line at all. The key is
    // hex, so it needs no quoting.
    if let Some(key) = docs_key {
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("Invalid portable documents key: {key:?}"));
        }
        discard_block.push_str(&format!(
            "{} {DISCARD_DOCS_FLAG} {key} >nul 2>&1\n",
            quote_for_cmd(current_exe)
        ));
    }

    let handoff_lock = update_handoff_lock_path(exe_dir);
    let ack = helper_ack_path(work_dir, attempt_id);
    let decision = helper_decision_path(work_dir, attempt_id);
    // The answer folder goes only once the confirmation is gone: the app
    // reads a confirmation still there, after creating this folder, as a
    // helper waiting for its answer (`answer_helper`).
    let del_handshake = format!(
        "{}if not exist {} rmdir {} >nul 2>&1\n",
        del_staged(&ack),
        quote_for_cmd(&ack),
        quote_for_cmd(&decision)
    );
    let body = format!(
        r#"@echo off
setlocal enableextensions disabledelayedexpansion
{code_page}
rem AeroFTP portable in-place update helper. The updater has already
rem copied the new exes, whole, next to the installed ones. This helper
rem holds the installation-scoped handoff lock across the app and CLI swaps
rem (`call :run_swap 9>>...`), then releases the persistent lock entry before
rem relaunching the new exe (so the relaunched app never inherits the handle),
rem and wipes the staged ZIP and extraction dir (issue #176).

if /I "%~1"=="--swap-inner" goto swap_inner

rem The outer process supervises the inner swap so even a failed lock
rem redirection returns here for the complete attempt cleanup. Its exit code
rem tells the app why an attempt stopped: {busy} when the lock was held.
set "AEROFTP_EXIT=1"
cmd.exe /D /C call "%~f0" --swap-inner
if errorlevel {busy} goto finish_busy
if errorlevel 1 goto finish_failed

rem Launch the new exe with cleanup arg pointing at the .old file.
start "" {current} --post-update-cleanup {old}

{del_handshake}del /F /Q "%~f0" & exit /b 0

:swap_inner
rem A redirection cmd cannot open (the lock held by another attempt) skips
rem the call and leaves errorlevel as it was, so the swap reports that it ran;
rem errorlevel is cleared first, so a call that ran nothing for another
rem reason (it sets 1) is not taken for the lock.
set "AEROFTP_SWAP_RAN="
ver >nul
call :run_swap 9>>{handoff_lock}
if defined AEROFTP_SWAP_RAN goto swap_ran
if errorlevel 1 exit /b 1
exit /b {busy}
:swap_ran
if errorlevel 1 exit /b 1
exit /b 0

:finish_busy
set "AEROFTP_EXIT={busy}"
:finish_failed
rem Both handoff rejection and swap failure reach this terminal block once.
rem `exit` without /b: the code is the process's, which the app reads.
{discard_block}{del_handshake}del /F /Q {zip} >nul 2>&1
del /F /Q {sigstore} >nul 2>&1
rmdir /S /Q {stage} >nul 2>&1
del /F /Q "%~f0" & exit %AEROFTP_EXIT%

:run_swap
set "AEROFTP_SWAP_RAN=1"
rem The staged exe is checked before the app hears anything: the app exits
rem on the answer below, and a helper that then found no exe to swap in
rem would end without relaunching it. Checked again where it is used.
if not exist {new_exe} exit /b 1
if exist {new_exe_folder} exit /b 1
rem Tell the app this helper holds the lock. One that cannot be written
rem stops the swap, as the app then reports the update as not applied.
if exist {ack_folder} exit /b 1
type nul > {ack} 2>nul
if not exist {ack} exit /b 1
rem The app answers by creating the answer folder, and only then reports
rem the restart and exits. Without the answer the helper creates that
rem folder itself and stops: one of the two creations succeeds, so the helper
rem swaps exactly when the app has reported the restart, and an app that
rem reported the update as not applied never has it applied later.
set ANSWER_WAIT=0
:answer_wait
if exist {decision_folder} goto answered
set /a ANSWER_WAIT+=1
if %ANSWER_WAIT% GEQ {answer_tries} goto answer_withdraw
ping 127.0.0.1 -n 2 >nul
goto answer_wait
:answer_withdraw
set ANSWER_WAIT=0
:answer_claim
mkdir {decision} >nul 2>&1 && exit /b 1
if exist {decision_folder} goto answered
set /a ANSWER_WAIT+=1
if %ANSWER_WAIT% GEQ {answer_tries} exit /b 1
ping 127.0.0.1 -n 2 >nul
goto answer_claim

:answered
ping 127.0.0.1 -n 3 >nul

if not exist {new_exe} goto replace_failed

rem Windows refuses to replace an exe a process still runs from, so retry
rem the replace, about once a second for 30 seconds, until the old
rem AeroFTP has exited. `move /Y` within one folder is a single rename that
rem replaces the target.
set RETRY=0
:replace_loop
rem Checked before every try: the copy can change while a try waits.
if exist {new_exe_folder} goto replace_failed
move /Y {new_exe} {current} >nul 2>&1
if not errorlevel 1 goto replace_done
set /a RETRY+=1
if %RETRY% GEQ 30 goto replace_failed
ping 127.0.0.1 -n 2 >nul
goto replace_loop

:replace_failed
rem The old exe never left the launch path: return the failure to the outer
rem supervisor, whose terminal block drops every artifact of this attempt.
exit /b 1

:replace_done
rem The app exe is the new one: replace the CLI exes.
{cli_block}
rem Wipe staged artifacts. Best-effort: a leftover here is invisible to
rem the user (cache dir + temp dir), but tidy is part of the portable
rem promise. `del` and `rmdir` swallow errors when the path is missing.
rem The sigstore sidecar (`<zip>.sigstore.json`) is normally removed by
rem download_update post-verification, but if the flow is interrupted
rem between download and removal the sidecar can survive. Clean it
rem here too so the staging dir reaches steady state == empty.
del /F /Q {zip} >nul 2>&1
del /F /Q {sigstore} >nul 2>&1
rmdir /S /Q {stage} >nul 2>&1
exit /b 0
"#,
        code_page = UTF8_CODE_PAGE,
        handoff_lock = quote_for_cmd(&handoff_lock),
        ack = quote_for_cmd(&ack),
        ack_folder = quote_folder_test(&ack),
        decision = quote_for_cmd(&decision),
        decision_folder = quote_folder_test(&decision),
        del_handshake = del_handshake,
        busy = HELPER_EXIT_BUSY,
        answer_tries = HELPER_ANSWER_TRIES,
        current = quote_for_cmd(current_exe),
        old = quote_for_cmd(&old_exe),
        new_exe = quote_for_cmd(&beside_path(current_exe, attempt_id)),
        new_exe_folder = quote_folder_test(&beside_path(current_exe, attempt_id)),
        discard_block = discard_block,
        cli_block = cli_block,
        zip = quote_for_cmd(downloaded_zip),
        sigstore = quote_for_cmd(&sigstore_sidecar(downloaded_zip)),
        stage = quote_for_cmd(&staged.stage_dir),
    );
    // CRLF: cmd finds a `goto` label by scanning the file, and in an LF-only
    // file it misses one at some offsets ("cannot find the batch label"),
    // which stopped this helper after the app swap with the CLI exes not
    // replaced. Measured on this script under %TEMP%: 7 of 150 folder-name
    // lengths with LF, none with CRLF.
    Ok(body.replace('\n', "\r\n"))
}

/// Spawn the helper script with the console suppressed.
///
/// Prior versions combined `CREATE_NO_WINDOW | DETACHED_PROCESS`, which on a
/// console-subsystem child (cmd.exe) produced a race in console allocation:
/// the window flashed for a frame before being destroyed, so the user saw a
/// black box appear and disappear during the auto-update. Microsoft's process-
/// creation-flags doc treats the two flags as effectively conflicting for
/// console children.
///
/// Candidate A: keep `CREATE_NO_WINDOW`, drop `DETACHED_PROCESS`, and pin
/// stdio to null so the helper does not inherit the parent's console handles.
/// The parent (AeroFTP) exits within milliseconds anyway, so true detachment
/// is not required: the child outlives the parent once the parent's console
/// handle is closed.
fn spawn_detached(script: &Path) -> Result<std::process::Child, String> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x08000000;

    std::process::Command::new("cmd.exe")
        .args(["/C", "call"])
        .arg(script)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to spawn helper: {e}"))
}

// ===========================================================================
// Post-update cleanup (called from main.rs on startup)
// ===========================================================================

const CLEANUP_FLAG: &str = "--post-update-cleanup";
const DISCARD_DOCS_FLAG: &str = "--discard-pending-docs";

fn discard_pending_docs_arg(args: &[String]) -> Option<&str> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == DISCARD_DOCS_FLAG {
            let key = iter.next()?.as_str();
            if !key.is_empty() && key.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(key);
            }
            return None;
        }
    }
    None
}

/// Walk argv looking for `--discard-pending-docs <attempt-token>`. When
/// present, discards only that update attempt's owned staged batch under the
/// shared `portable_docs` batch mutex (restoring any set-aside batch) and
/// returns `true` so `main.rs` exits immediately without booting the GUI.
pub fn try_handle_discard_pending_docs_arg() -> bool {
    let args: Vec<String> = std::env::args().collect();
    let Some(key) = discard_pending_docs_arg(&args) else {
        return false;
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            portable_docs::discard_pending_docs(exe_dir, key);
        }
    }
    true
}

/// Walk argv looking for `--post-update-cleanup <path>`. If present, spawn
/// a detached thread that retries `remove_file` for up to 30 seconds with
/// 2-second intervals, then schedules `MoveFileEx(MOVEFILE_DELAY_UNTIL_REBOOT)`
/// as a last resort.
///
/// Called from `main.rs` before `run()` so the cleanup runs in the
/// background while Tauri starts up.
pub fn try_handle_post_update_cleanup_arg() {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == CLEANUP_FLAG {
            if let Some(target) = args.next() {
                let target = PathBuf::from(target);
                std::thread::spawn(move || cleanup_old_exe(&target));
            }
            return;
        }
    }
}

/// How long the pass before the window waits for the lock of the batches.
const START_LOCK_WAIT: Duration = Duration::from_millis(500);

fn has_pending_batch(exe_dir: &Path) -> bool {
    exe_dir.join(portable_docs::PENDING_DIR).exists()
        || exe_dir.join(portable_docs::NEXT_DIR).exists()
        || exe_dir.join(portable_docs::PREV_DIR).exists()
}

fn run_first_startup_pass(
    exe_dir: &Path,
    own_key: impl FnOnce() -> Option<String>,
) -> Option<(String, portable_docs::Pending)> {
    if !has_pending_batch(exe_dir) {
        return None;
    }
    let rename = |from: &Path, to: &Path| std::fs::rename(from, to);
    // The pass before the window waits a moment for the lock at most: a
    // stalled staging in another process must not keep the app from opening.
    own_key().map(|own_key| {
        let first =
            portable_docs::install_pending_docs_within(exe_dir, &own_key, START_LOCK_WAIT, rename);
        (own_key, first)
    })
}

fn run_startup_retry_worker(
    exe_dir: &Path,
    first: Option<(String, portable_docs::Pending)>,
    rounds: u32,
    pause: Duration,
    mut own_key: impl FnMut() -> Option<String>,
    replace: impl Fn(&Path, &Path) -> std::io::Result<()>,
    sleep: impl Fn(Duration),
) -> Option<portable_docs::Pending> {
    let mut left = rounds;
    let found = first.or_else(|| loop {
        if let Some(key) = own_key() {
            let pass = portable_docs::install_pending_docs(exe_dir, &key, &replace);
            return Some((key, pass));
        }
        if left == 0 {
            return None;
        }
        left -= 1;
        sleep(pause);
    });
    let (own_key, first) = found?;
    let first = match first {
        portable_docs::Pending::Unavailable(_) => {
            portable_docs::install_pending_docs(exe_dir, &own_key, &replace)
        }
        first => first,
    };
    Some(portable_docs::retry_held(
        exe_dir, &own_key, first, left, pause, replace, sleep,
    ))
}

/// Installs the documents a portable update staged beside the exes
/// (`portable_docs`). The first pass runs before the app opens a window; it
/// takes the time of a hash of the exe and four renames, and only when a
/// batch is there. It waits `START_LOCK_WAIT` at most for the lock: when
/// another process holds it, the batches are left as they are and the pass
/// runs in the background instead (the About dialog only ever opens this
/// exe's own batch). The held documents then share one budget of 30 passes a
/// second apart in a detached thread; one still held is installed at a later
/// start. Each outcome goes to the app log once the app runs.
pub fn install_pending_docs_at_start() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(exe_dir) = exe.parent().map(Path::to_path_buf) else {
        return;
    };
    if !has_pending_batch(&exe_dir) {
        return;
    }
    let rename = |from: &Path, to: &Path| std::fs::rename(from, to);
    let first = run_first_startup_pass(&exe_dir, portable_docs::running_exe_key);
    std::thread::spawn(move || {
        // The app log is set up by then.
        std::thread::sleep(Duration::from_secs(2));
        // A key that could not be read before the window (it is not kept
        // then) or a lock that did not come in time: the pass runs here, in
        // the background, retrying key reads and held files within the shared
        // 30-pass startup budget.
        let Some(outcome) = run_startup_retry_worker(
            &exe_dir,
            first,
            30,
            Duration::from_secs(1),
            portable_docs::running_exe_key,
            rename,
            std::thread::sleep,
        ) else {
            log::warn!("portable update: cannot read the running exe, the staged documents wait");
            return;
        };
        match outcome {
            portable_docs::Pending::None => {}
            portable_docs::Pending::Stale => {
                log::info!("portable update: removed staged documents that belong to another exe");
            }
            portable_docs::Pending::Unavailable(e) => {
                log::warn!("portable update: the staged documents wait ({e})");
            }
            portable_docs::Pending::Docs(outcomes) => {
                for (name, outcome) in outcomes {
                    let line = portable_docs::outcome_line(name, &outcome);
                    if outcome == portable_docs::Outcome::Installed {
                        log::info!("{line}");
                    } else {
                        log::warn!("{line}");
                    }
                }
            }
        }
    });
}

/// Retry-with-backoff delete of the `.old` exe left behind by the portable
/// update helper. Final fallback: schedule deletion at next reboot.
fn cleanup_old_exe(path: &Path) {
    if !path.exists() {
        return;
    }

    // Wait 2s for the cmd helper to fully release any handles.
    std::thread::sleep(std::time::Duration::from_secs(2));

    for attempt in 1..=15 {
        match std::fs::remove_file(path) {
            Ok(_) => {
                log::info!("post-update cleanup: removed {}", path.display());
                return;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                log::debug!(
                    "post-update cleanup: attempt {} failed for {}: {}",
                    attempt,
                    path.display(),
                    e
                );
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
    }

    // Last resort: schedule deletion at next reboot via Win32 API.
    schedule_deletion_at_reboot(path);
}

/// `MoveFileExW(target, NULL, MOVEFILE_DELAY_UNTIL_REBOOT)` queues the
/// file for deletion at the next OS startup. Used when we can't get a
/// delete handle within 30 seconds (rare; usually means the user's AV
/// is still scanning the .old).
fn schedule_deletion_at_reboot(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: wide is a NUL-terminated Vec<u16> that outlives the call; a null destination with MOVEFILE_DELAY_UNTIL_REBOOT schedules deletion of the source path.
    let ok = unsafe {
        MoveFileExW(
            PCWSTR::from_raw(wide.as_ptr()),
            PCWSTR::null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        )
    };
    match ok {
        Ok(()) => log::warn!(
            "post-update cleanup: scheduled deletion at next reboot for {}",
            path.display()
        ),
        Err(e) => log::error!(
            "post-update cleanup: schedule-at-reboot failed for {}: {:?}",
            path.display(),
            e
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD_EXE: &[u8] = b"old exe";
    const NEW_EXE: &[u8] = b"new exe, longer";

    /// A portable install and a staged update, laid out as the updater finds
    /// them: the exe in its folder, the extracted ZIP in a stage folder.
    struct Fixture {
        root: tempfile::TempDir,
        app: PathBuf,
        current: PathBuf,
        staged: StagedPortable,
        zip: PathBuf,
        log: PathBuf,
    }

    fn fixture() -> Fixture {
        fixture_in("app")
    }

    /// The fixture with the app in the folder `app_name` of the temp dir.
    fn fixture_in(app_name: &str) -> Fixture {
        let root = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(root.path().join("logs")).expect("log dir");
        let log = root.path().join("logs").join(crate::portable::APP_LOG_FILE);
        let app = root.path().join(app_name);
        std::fs::create_dir(&app).expect("app dir");
        let current = app.join("AeroFTP.exe");
        std::fs::write(&current, OLD_EXE).expect("old exe");
        let stage_dir = root.path().join("stage");
        std::fs::create_dir(&stage_dir).expect("stage dir");
        let new_exe = stage_dir.join("AeroFTP.exe");
        std::fs::write(&new_exe, NEW_EXE).expect("new exe");
        let marker = stage_dir.join("portable.marker");
        std::fs::write(&marker, b"portable").expect("marker");
        let zip = root.path().join("AeroFTP_portable.zip");
        std::fs::write(&zip, b"zip").expect("zip");
        Fixture {
            root,
            app,
            current,
            staged: StagedPortable {
                new_exe,
                new_marker: Some(marker),
                new_readme: None,
                new_license: None,
                new_notices: None,
                stage_dir,
            },
            zip,
            log,
        }
    }

    /// The entries of the portable ZIP the CI builds, in its order (build.yml,
    /// "Create Windows portable ZIP").
    const CI_ZIP_ENTRIES: [(&str, &[u8]); 7] = [
        ("AeroFTP.exe", NEW_EXE),
        ("aeroftp-cli.exe", b"new cli"),
        ("aeroftp-dispatch.exe", b"new dispatch"),
        ("portable.marker", b"portable"),
        ("README.txt", b"readme"),
        ("LICENSE.txt", b"license"),
        ("THIRD-PARTY-NOTICES.md", b"notices"),
    ];

    /// The same ZIP with the bridge copy of the app the CI adds now.
    const BRIDGE_ZIP_ENTRIES: [(&str, &[u8]); 8] = [
        ("AeroFTP.exe", NEW_EXE),
        ("aeroftp-app.exe", NEW_EXE),
        ("aeroftp-cli.exe", b"new cli"),
        ("aeroftp-dispatch.exe", b"new dispatch"),
        ("portable.marker", b"portable"),
        ("README.txt", b"readme"),
        ("LICENSE.txt", b"license"),
        ("THIRD-PARTY-NOTICES.md", b"notices"),
    ];

    /// How the updater of 4.0.8 to 4.2.4 picked the app exe: the first
    /// `.exe` of the extracted ZIP, in the order the folder lists.
    fn first_exe_as_before(dir: &Path) -> PathBuf {
        std::fs::read_dir(dir)
            .expect("stage dir")
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.is_file()
                    && path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            })
            .expect("an exe")
    }

    fn portable_zip(dir: &Path, entries: &[(&str, &[u8])]) -> PathBuf {
        use std::io::Write;
        let path = dir.join(format!("portable-{}.zip", entries.len()));
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).expect("zip"));
        for (name, bytes) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .expect("entry");
            zip.write_all(bytes).expect("write entry");
        }
        zip.finish().expect("finish zip");
        path
    }

    /// Each CLI exe with its installed and its updated content.
    const CLI_FILES: [(&str, &[u8], &[u8]); 2] = [
        ("aeroftp-cli.exe", b"old cli", b"new cli"),
        ("aeroftp-dispatch.exe", b"old dispatch", b"new dispatch"),
    ];

    /// Installed CLI exes next to the app, and the update's in the stage.
    fn with_cli(fx: &Fixture) {
        for (name, old, new) in CLI_FILES {
            std::fs::write(fx.app.join(name), old).expect("installed cli");
            std::fs::write(fx.staged.stage_dir.join(name), new).expect("staged cli");
        }
    }

    /// What `install_with_helper` does before it spawns the helper: stage the
    /// new exes next to the installed ones, then write the script.
    fn script_for(fx: &Fixture) -> String {
        script_for_attempt(fx, &random_suffix()).0
    }

    fn script_for_attempt(fx: &Fixture, attempt_id: &str) -> (String, StagedUpdate) {
        script_for_attempt_in(fx, attempt_id, fx.root.path())
    }

    /// `script_for_attempt` with the helper's work folder `work_dir`.
    fn script_for_attempt_in(
        fx: &Fixture,
        attempt_id: &str,
        work_dir: &Path,
    ) -> (String, StagedUpdate) {
        let staged_update =
            stage_update_with(&fx.staged, &fx.current, attempt_id, None).expect("staged");
        let script = portable_helper_script(
            &fx.staged,
            &fx.current,
            &staged_update.attempt_id,
            &staged_update.cli,
            staged_update.docs_key.as_deref(),
            Some(&fx.log),
            &fx.zip,
            work_dir,
        )
        .expect("script");
        (script, staged_update)
    }

    /// Removes every attempt-scoped staged copy of `exe_name` in `app_dir`
    /// (`<exe_name>.*.new`), used by failed-swap helper tests.
    fn remove_staged_exes(app_dir: &Path, exe_name: &str) {
        let prefix = format!("{exe_name}.");
        let mut removed = 0usize;
        for entry in std::fs::read_dir(app_dir).expect("read app dir").flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&prefix) && name.ends_with(".new") {
                std::fs::remove_file(entry.path()).expect("staged exe");
                removed += 1;
            }
        }
        assert!(
            removed > 0,
            "expected staged copy of {exe_name} in {}",
            app_dir.display()
        );
    }

    fn has_staged_exe(app_dir: &Path, exe_name: &str) -> bool {
        let prefix = format!("{exe_name}.");
        std::fs::read_dir(app_dir)
            .expect("read app dir")
            .flatten()
            .any(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with(&prefix) && name.ends_with(".new")
            })
    }

    fn read(fx: &Fixture, name: &str) -> Vec<u8> {
        std::fs::read(fx.app.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    const THREE_EXES: [&str; 3] = ["AeroFTP.exe", "aeroftp-cli.exe", "aeroftp-dispatch.exe"];

    const CHILD_DISCARD_EXE: &str = "AEROFTP_TEST_DISCARD_EXE";
    const CHILD_DISCARD_KEY: &str = "AEROFTP_TEST_DISCARD_KEY";
    const CHILD_DISCARD_DONE: &str = "AEROFTP_TEST_DISCARD_DONE";

    /// Child process helper invoked by `runnable` in place of the fake 15-byte
    /// `AeroFTP.exe --discard-pending-docs <token>`, running the real unbounded
    /// `portable_docs::discard_pending_docs`. Its test-only lock instrumentation
    /// writes the timeout marker from that very call, only for `TimedOut`.
    #[test]
    #[ignore = "invoked by failed-swap helper tests via runnable()"]
    fn child_discard_pending_docs() {
        let (Some(exe), Some(token)) = (
            std::env::var_os(CHILD_DISCARD_EXE),
            std::env::var(CHILD_DISCARD_KEY).ok(),
        ) else {
            return;
        };
        let exe_path = PathBuf::from(exe);
        if let Some(exe_dir) = exe_path.parent() {
            portable_docs::discard_pending_docs(exe_dir, &token);
        }
        if let Some(done) = std::env::var_os(CHILD_DISCARD_DONE) {
            let _ = std::fs::write(done, b"done");
        }
    }

    /// The script as the helper runs it, minus the waits (`ping`) and the
    /// relaunch (`start`), which would launch the test's fake exe. A failed
    /// swap's `{current} --discard-pending-docs <key>` line is routed through
    /// this test binary's `child_discard_pending_docs` helper (keeping the
    /// exact cmd-escaped `{current}` path so `%VAR%` handling is still tested).
    ///
    /// The app's answer to the helper's confirmation is given at once: the
    /// answer folder is created right after the confirmation is written.
    fn runnable(script: &str) -> Vec<String> {
        runnable_answered(script, AppAnswer::AtOnce)
    }

    /// Who answers the helper's confirmation in a test.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum AppAnswer {
        /// The script itself, at once, as an app that is waiting does.
        AtOnce,
        /// Nobody: the helper's wait for the answer runs without its pauses.
        Never,
        /// The test, through the app's `await_helper_acceptance`: the wait for
        /// the answer keeps its pauses, so the app has its time.
        ByTheApp,
    }

    /// The answer folder of a script: the folder its wait for the answer
    /// tests for (`if exist "<folder>\" goto answered`), quoted for cmd.
    fn answer_folder(script: &str) -> String {
        script
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("if exist ")?
                    .strip_suffix(" goto answered")?
                    .strip_suffix("\\\"")
                    .map(|path| format!("{path}\""))
            })
            .expect("the wait for the app's answer")
    }

    fn runnable_answered(script: &str, answer: AppAnswer) -> Vec<String> {
        let test_exe = quote_for_cmd(&std::env::current_exe().expect("test exe"));
        let marker = format!(" {DISCARD_DOCS_FLAG} ");
        let answer_line = format!("mkdir {} >nul 2>&1\r\n", answer_folder(script));
        let mut in_answer_wait = false;
        script
            .split_inclusive('\n')
            .map(|line| {
                let trimmed = line.trim_start();
                if trimmed.trim_end() == ":answer_wait" {
                    in_answer_wait = true;
                    if answer == AppAnswer::AtOnce {
                        return format!("{answer_line}{line}");
                    }
                } else if trimmed.trim_end() == "goto answer_wait" {
                    in_answer_wait = false;
                }
                if trimmed.starts_with("ping ") && in_answer_wait && answer == AppAnswer::ByTheApp
                {
                    line.to_string()
                } else if trimmed.starts_with("ping ") || trimmed.starts_with("start ") {
                    "rem\r\n".to_string()
                } else if let Some((exe_part, rest)) = trimmed.split_once(&marker) {
                    let key = rest.split_whitespace().next().unwrap_or("");
                    let raw_exe = exe_part.trim().trim_matches('"');
                    format!(
                        "set \"{CHILD_DISCARD_EXE}={raw_exe}\"\r\nset \"{CHILD_DISCARD_KEY}={key}\"\r\n{test_exe} --exact windows_update_helper::tests::child_discard_pending_docs --ignored >nul 2>&1\r\n"
                    )
                } else {
                    line.to_string()
                }
            })
            .collect()
    }

    fn run(fx: &Fixture, lines: &[String]) -> std::process::ExitStatus {
        run_env(fx, lines, &[])
    }

    /// `run` with `env` set for the helper.
    fn run_env(fx: &Fixture, lines: &[String], env: &[(&str, &str)]) -> std::process::ExitStatus {
        let script = fx.root.path().join("helper.cmd");
        std::fs::write(&script, lines.concat()).expect("write script");
        std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "call"])
            .arg(&script)
            .envs(env.iter().copied())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run cmd.exe")
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    fn with_handoff_lock(mut names: Vec<String>) -> Vec<String> {
        names.push(UPDATE_HANDOFF_LOCK_FILE.to_string());
        names.sort();
        names
    }

    /// The helper can be stopped between any two of its lines (killed, logged
    /// off, power lost). Each run below stops it after one more line. At every
    /// point the launch path has to hold a whole exe, the old one or the new
    /// one, and so does each CLI exe; and while the app exe is the old one the
    /// CLI exes are too. The helper used to move the running exe to `.old`
    /// first and then move the new one in from %TEMP%: stopped in between,
    /// there was no exe to start.
    #[test]
    fn the_launch_path_holds_a_whole_exe_wherever_the_helper_stops() {
        let first = fixture();
        with_cli(&first);
        let lines = runnable(&script_for(&first));
        for stop_after in 0..=lines.len() {
            let fx = fixture();
            with_cli(&fx);
            let lines = runnable(&script_for(&fx));
            run(&fx, &lines[..stop_after]);
            let at = |line: usize| {
                format!(
                    "stopped after line {line}: {:?}",
                    lines.get(line.wrapping_sub(1))
                )
            };
            let app = std::fs::read(&fx.current)
                .unwrap_or_else(|_| panic!("no exe at the launch path, {}", at(stop_after)));
            assert!(
                app == OLD_EXE || app == NEW_EXE,
                "a partial exe at the launch path, {}",
                at(stop_after)
            );
            for (name, old, new) in CLI_FILES {
                let cli = read(&fx, name);
                assert!(
                    cli == old || cli == new,
                    "{name} partial, {}",
                    at(stop_after)
                );
                if app == OLD_EXE {
                    assert_eq!(cli, old, "{name} newer than the app, {}", at(stop_after));
                }
            }
        }
    }

    /// Run to the end, the update leaves the three new exes and the new marker
    /// in the app folder and nothing else, and removes the download and the
    /// stage.
    #[test]
    fn a_complete_run_installs_the_new_exes_and_leaves_nothing_beside_them() {
        let fx = fixture();
        with_cli(&fx);
        let script = script_for(&fx);
        assert!(
            script.contains(&format!(
                "start \"\" {} --post-update-cleanup",
                quote_for_cmd(&fx.current)
            )),
            "the helper relaunches the exe at the launch path"
        );
        run(&fx, &runnable(&script));
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
        assert_eq!(read(&fx, "aeroftp-cli.exe"), b"new cli");
        assert_eq!(read(&fx, "aeroftp-dispatch.exe"), b"new dispatch");
        // The marker waits beside the exes until the new app starts.
        assert!(fx.app.join(portable_docs::NEXT_DIR).is_dir());
        assert_eq!(
            start_new_app(&fx),
            portable_docs::Pending::Docs(vec![(
                "portable.marker",
                portable_docs::Outcome::Installed
            )])
        );
        let mut expected: Vec<String> = THREE_EXES.iter().map(|n| n.to_string()).collect();
        expected.push("portable.marker".to_string());
        assert_eq!(names_in(&fx.app), with_handoff_lock(expected));
        assert!(!fx.zip.exists());
        assert!(!fx.staged.stage_dir.exists());
        assert!(!fx.log.exists(), "nothing to log");
    }

    /// Each document beside the exes with its installed and its updated content.
    const DOC_FILES: [(&str, &[u8], &[u8]); 3] = [
        ("README.txt", b"old readme", b"new readme"),
        ("LICENSE.txt", b"old license", b"new license"),
        ("THIRD-PARTY-NOTICES.md", b"old notices", b"new notices"),
    ];

    /// What the new app does at its start: install the documents the update
    /// staged beside the exes, for the exe now at the launch path.
    fn start_new_app(fx: &Fixture) -> portable_docs::Pending {
        let key = portable_docs::exe_key(&fx.current).expect("exe key");
        portable_docs::install_pending_docs(&fx.app, &key, |from, to| std::fs::rename(from, to))
    }

    /// The installed documents and the update's in the stage, picked up as
    /// the ZIP's.
    fn with_docs(fx: &mut Fixture, installed: impl Fn(&str) -> bool) {
        for (name, old, new) in DOC_FILES {
            std::fs::write(fx.staged.stage_dir.join(name), new).expect("staged file");
            if installed(name) {
                std::fs::write(fx.app.join(name), old).expect("installed file");
            }
        }
        fx.staged.new_readme = Some(fx.staged.stage_dir.join("README.txt"));
        fx.staged.new_license = Some(fx.staged.stage_dir.join("LICENSE.txt"));
        fx.staged.new_notices = Some(fx.staged.stage_dir.join("THIRD-PARTY-NOTICES.md"));
    }

    /// The update replaces the installed README, LICENSE and third-party
    /// notices with the ones of the new version, when the new app starts:
    /// the notices list what the new exes ship. The helper copies none of
    /// them, and the stage is gone before the new app reads them.
    #[test]
    fn the_update_replaces_the_readme_the_license_and_the_third_party_notices() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let script = script_for(&fx);
        // The helper copies no document (its failed-swap cleanup names them):
        // the bytes below show the README old after the helper, new after
        // the start.
        run(&fx, &runnable(&script));
        assert!(!fx.staged.stage_dir.exists());
        assert_eq!(
            read(&fx, "README.txt"),
            b"old readme",
            "installed at the new app's start"
        );
        let portable_docs::Pending::Docs(outcomes) = start_new_app(&fx) else {
            panic!("staged documents")
        };
        assert!(outcomes
            .iter()
            .all(|(_, o)| *o == portable_docs::Outcome::Installed));
        assert_eq!(read(&fx, "README.txt"), b"new readme");
        assert_eq!(read(&fx, "LICENSE.txt"), b"new license");
        assert_eq!(read(&fx, "THIRD-PARTY-NOTICES.md"), b"new notices");
        assert!(!fx.app.join(portable_docs::PENDING_DIR).exists());
    }

    /// An installed document held open without delete sharing (an editor)
    /// refuses the rename: the installed one is kept, the new one waits
    /// beside the exes (the About dialog opens it), the other documents are
    /// installed, and once the editor lets go a later start installs it.
    #[test]
    fn a_document_in_use_waits_and_is_installed_once_released() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let script = script_for(&fx);
        let held = hold(&fx.app.join("THIRD-PARTY-NOTICES.md"));
        run(&fx, &runnable(&script));
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
        let portable_docs::Pending::Docs(outcomes) = start_new_app(&fx) else {
            panic!("staged documents")
        };
        let notices = &outcomes
            .iter()
            .find(|(n, _)| *n == "THIRD-PARTY-NOTICES.md")
            .expect("notices")
            .1;
        assert!(notices.waits(), "{notices:?}");
        assert!(
            !portable_docs::outcome_line("THIRD-PARTY-NOTICES.md", notices)
                .contains("could not be replaced")
        );
        assert_eq!(read(&fx, "THIRD-PARTY-NOTICES.md"), b"old notices");
        assert_eq!(read(&fx, "README.txt"), b"new readme");
        assert_eq!(read(&fx, "LICENSE.txt"), b"new license");
        let pending = portable_docs::own_pending_notices(&fx.app, || {
            portable_docs::exe_key(&fx.current).ok()
        })
        .expect("the About dialog gets the new exe's pending notices");
        assert_eq!(
            std::fs::read(pending).expect("pending notices"),
            b"new notices"
        );
        drop(held);
        assert_eq!(
            start_new_app(&fx),
            portable_docs::Pending::Docs(vec![(
                "THIRD-PARTY-NOTICES.md",
                portable_docs::Outcome::Installed
            )])
        );
        assert_eq!(read(&fx, "THIRD-PARTY-NOTICES.md"), b"new notices");
        assert!(!fx.app.join(portable_docs::PENDING_DIR).exists());
    }

    /// The old exe's own notices are still pending, and an editor holds
    /// them without delete sharing: the new app cannot remove that batch, so
    /// it installs from its next batch. The About dialog never gets the old
    /// exe's notices: it gets the new exe's while they wait, and the
    /// installed ones once they are installed.
    #[test]
    fn old_pending_notices_held_across_the_promotion_are_never_offered() {
        for installed_held in [false, true] {
            let mut fx = fixture();
            with_docs(&mut fx, |_| true);
            let old_notices = fx.root.path().join("old-notices.md");
            std::fs::write(&old_notices, b"old exe's notices").expect("old pending notices");
            portable_docs::stage_pending_docs(
                &fx.app,
                &fx.current,
                &[(&old_notices, "THIRD-PARTY-NOTICES.md")],
                "old",
            )
            .expect("stage old batch");
            let current = fx.app.join(portable_docs::PENDING_DIR);
            std::fs::rename(fx.app.join(portable_docs::NEXT_DIR), &current)
                .expect("promote old batch");
            let script = script_for(&fx);
            let held_old = hold(&current.join("THIRD-PARTY-NOTICES.md"));
            let held_installed =
                installed_held.then(|| hold(&fx.app.join("THIRD-PARTY-NOTICES.md")));
            run(&fx, &runnable(&script));
            assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
            let new_key = portable_docs::exe_key(&fx.current).expect("new key");
            start_new_app(&fx);
            assert!(
                current.join("THIRD-PARTY-NOTICES.md").is_file(),
                "the editor keeps the old batch"
            );
            let offered = portable_docs::own_pending_notices(&fx.app, || Some(new_key.clone()));
            if installed_held {
                let offered = offered.expect("the new notices wait in the next batch");
                assert_eq!(std::fs::read(&offered).expect("offered"), b"new notices");
                assert_eq!(read(&fx, "THIRD-PARTY-NOTICES.md"), b"old notices");
            } else {
                assert_eq!(offered, None, "the new notices are installed");
                assert_eq!(read(&fx, "THIRD-PARTY-NOTICES.md"), b"new notices");
            }
            drop(held_installed);
            drop(held_old);
            start_new_app(&fx);
            assert_eq!(read(&fx, "THIRD-PARTY-NOTICES.md"), b"new notices");
            assert_eq!(
                portable_docs::own_pending_notices(&fx.app, || Some(new_key.clone())),
                None
            );
            assert!(!current.exists(), "the old batch goes once released");
        }
    }

    /// A directory with a document's name, empty or not, is left as it is:
    /// the rename names that exact path and never writes inside it. The
    /// outcome says so, and the other documents are installed.
    #[test]
    fn a_directory_at_a_document_path_is_left_unchanged_and_the_outcome_says_so() {
        for nested in [true, false] {
            let mut fx = fixture();
            with_docs(&mut fx, |name| name != "THIRD-PARTY-NOTICES.md");
            let dir = fx.app.join("THIRD-PARTY-NOTICES.md");
            std::fs::create_dir(&dir).expect("directory at the document path");
            if nested {
                std::fs::write(dir.join("THIRD-PARTY-NOTICES.md"), b"sentinel").expect("sentinel");
            }
            let script = script_for(&fx);
            run(&fx, &runnable(&script));
            let portable_docs::Pending::Docs(outcomes) = start_new_app(&fx) else {
                panic!("staged documents")
            };
            assert_eq!(
                outcomes[3],
                ("THIRD-PARTY-NOTICES.md", portable_docs::Outcome::Directory)
            );
            assert!(dir.is_dir());
            if nested {
                assert_eq!(
                    std::fs::read(dir.join("THIRD-PARTY-NOTICES.md")).expect("sentinel"),
                    b"sentinel"
                );
                assert_eq!(names_in(&dir), vec!["THIRD-PARTY-NOTICES.md".to_string()]);
            } else {
                assert!(names_in(&dir).is_empty());
            }
            assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
            assert_eq!(read(&fx, "README.txt"), b"new readme");
            assert_eq!(
                portable_docs::outcome_line("THIRD-PARTY-NOTICES.md", &outcomes[3].1),
                "portable update: THIRD-PARTY-NOTICES.md is a directory, nothing was written into it"
            );
        }
    }

    /// A swap that fails drops the update's batch with the staged exes, and
    /// keeps the old exe's documents still pending: its next start installs
    /// them.
    #[test]
    fn a_failed_swap_drops_the_update_s_documents_and_keeps_the_old_exe_s() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        // The old exe's notices are still pending from its own update.
        let old_notices = fx.root.path().join("old-exe-notices.md");
        std::fs::write(&old_notices, b"old exe's notices").expect("pending notices");
        portable_docs::stage_pending_docs(
            &fx.app,
            &fx.current,
            &[(&old_notices, "THIRD-PARTY-NOTICES.md")],
            "old",
        )
        .expect("stage old batch");
        std::fs::rename(
            fx.app.join(portable_docs::NEXT_DIR),
            fx.app.join(portable_docs::PENDING_DIR),
        )
        .expect("promote old batch to current");
        let old_key = portable_docs::exe_key(&fx.current).expect("old key");
        let (script, staged) = script_for_attempt(&fx, "nosidecar01");
        drop(staged);
        assert!(fx.app.join(portable_docs::NEXT_DIR).is_dir());
        // The new exe is gone before the helper runs: the swap fails, and
        // the helper says so before it confirms, so the app never reports a
        // restart it would exit on with no relaunch to follow.
        remove_staged_exes(&fx.app, "AeroFTP.exe");
        let mut helper = spawn_script(&fx, &runnable_answered(&script, AppAnswer::ByTheApp));
        let (outcome, _) = app_waits_for(&mut helper, fx.root.path(), "nosidecar01");
        assert_eq!(outcome, HelperAcceptance::Stopped);
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);
        assert!(!fx.app.join(portable_docs::NEXT_DIR).exists());
        assert_eq!(read(&fx, "README.txt"), b"old readme");
        // The old exe starts again and installs its own pending notices.
        assert_eq!(
            portable_docs::install_pending_docs(&fx.app, &old_key, |from, to| std::fs::rename(
                from, to
            )),
            portable_docs::Pending::Docs(vec![(
                "THIRD-PARTY-NOTICES.md",
                portable_docs::Outcome::Installed
            )])
        );
        assert_eq!(read(&fx, "THIRD-PARTY-NOTICES.md"), b"old exe's notices");
    }

    /// A path is never expanded by the helper: in a folder whose name holds
    /// `%AEROFTP_TEST_DIR%`, set to `other` for the helper, a failed swap
    /// drops only this folder's next batch, never the one of the folder that
    /// name would expand to, and a complete run installs the new exe here.
    #[test]
    fn a_folder_name_with_percent_signs_is_the_folder_the_helper_works_in() {
        const VAR: (&str, &str) = ("AEROFTP_TEST_DIR", "other");
        let mut fx = fixture_in("app%AEROFTP_TEST_DIR%");
        with_docs(&mut fx, |_| true);
        let other = fx.root.path().join("appother");
        let other_next = other.join(portable_docs::NEXT_DIR);
        std::fs::create_dir_all(&other_next).expect("other next batch");
        std::fs::write(other_next.join("README.txt"), b"other readme").expect("other readme");
        std::fs::write(other_next.join("exe.key"), b"other key").expect("other key");
        std::fs::write(other.join("AeroFTP.exe"), b"other exe").expect("other exe");
        let script = script_for(&fx);
        assert!(fx.app.join(portable_docs::NEXT_DIR).is_dir());
        remove_staged_exes(&fx.app, "AeroFTP.exe");
        run_env(&fx, &runnable(&script), &[VAR]);
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);
        assert!(!fx.app.join(portable_docs::NEXT_DIR).exists());
        assert_eq!(
            std::fs::read(other_next.join("README.txt")).expect("kept"),
            b"other readme"
        );
        assert_eq!(
            std::fs::read(other_next.join("exe.key")).expect("kept"),
            b"other key"
        );
        assert_eq!(
            std::fs::read(other.join("AeroFTP.exe")).expect("kept"),
            b"other exe"
        );
        // A whole run in such a folder replaces the exe there, and only there.
        let fx = fixture_in("app%AEROFTP_TEST_DIR%");
        let other = fx.root.path().join("appother");
        std::fs::create_dir(&other).expect("other app");
        std::fs::write(other.join("AeroFTP.exe"), b"other exe").expect("other exe");
        let script = script_for(&fx);
        run_env(&fx, &runnable(&script), &[VAR]);
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
        assert_eq!(
            std::fs::read(other.join("AeroFTP.exe")).expect("kept"),
            b"other exe"
        );
    }

    /// A folder name outside ASCII (`%TEMP%` of a user named Müller) is the
    /// folder the helper works in, and the script sits in it, as in
    /// production. Launched as the app launches it (`spawn_detached`), in a
    /// console whose code page is not UTF-8 (437 here), the helper writes its
    /// confirmation where the app waits for it, takes the app's answer and
    /// swaps the exe in an app folder outside ASCII too.
    #[test]
    fn folder_names_outside_ascii_are_the_folders_the_helper_works_in() {
        let mut fx = fixture_in("app-Müller");
        with_docs(&mut fx, |_| true);
        let work = fx.root.path().join("Temp-Müller");
        std::fs::create_dir(&work).expect("work dir");
        let (script, staged) = script_for_attempt_in(&fx, "unicode01", &work);
        drop(staged);
        let relaunched = fx.root.path().join("relaunched.marker");
        let lines = runnable_answered(&marking_relaunch(&script, &relaunched), AppAnswer::ByTheApp);
        let path = work.join("helper.cmd");
        std::fs::write(&path, format!("@chcp 437 >nul\r\n{}", lines.concat()))
            .expect("write script");
        let mut helper = HelperProcess(spawn_detached(&path).expect("spawn helper"));
        let (outcome, status) = app_waits_for(&mut helper, &work, "unicode01");
        assert_eq!(outcome, HelperAcceptance::Accepted);
        assert!(status.is_some(), "the helper ends by itself");
        assert!(relaunched.exists(), "the swap path relaunches");
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
        assert!(!has_staged_exe(&fx.app, "AeroFTP.exe"));
        assert!(!helper_ack_path(&work, "unicode01").exists());
        assert!(!helper_decision_path(&work, "unicode01").exists());
    }

    /// The NSIS helper runs the setup it was given at a path outside ASCII
    /// (the Downloads folder of a user named Müller), from a script in a
    /// `%TEMP%` outside ASCII too, in a console whose code page is not UTF-8.
    /// The setup here is a script that leaves a mark.
    #[test]
    fn the_nsis_helper_runs_a_setup_whose_path_is_outside_ascii() {
        let root = tempfile::tempdir().expect("temp dir");
        let downloads = root.path().join("Downloads-Müller");
        std::fs::create_dir(&downloads).expect("downloads");
        let ran = root.path().join("setup-ran.marker");
        let setup = downloads.join("AeroFTP-setup.cmd");
        std::fs::write(&setup, format!("@type nul > {}\r\n", quote_for_cmd(&ran))).expect("setup");
        let script = nsis_helper_script(&setup, &root.path().join("AeroFTP.exe"));
        let lines: String = script
            .lines()
            .map(|line| {
                let trimmed = line.trim_start();
                if trimmed.starts_with("ping ") || trimmed.starts_with("start ") {
                    "rem\r\n".to_string()
                } else {
                    format!("{line}\r\n")
                }
            })
            .collect();
        let temp = root.path().join("Temp-Müller");
        std::fs::create_dir(&temp).expect("temp dir");
        let path = temp.join("helper.cmd");
        std::fs::write(&path, format!("@chcp 437 >nul\r\n{lines}")).expect("write script");
        let mut helper = HelperProcess(spawn_detached(&path).expect("spawn helper"));
        let status = helper.finish(Duration::from_secs(60));
        assert!(status.is_some(), "the helper ends by itself");
        assert!(ran.exists(), "the setup at that path ran");
    }

    /// A failed swap removes the next batch by the names a staging writes:
    /// a file nobody staged keeps the folder, and its content, as it is.
    #[test]
    fn a_failed_swap_keeps_a_file_nobody_staged_in_the_next_batch() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let script = script_for(&fx);
        let next = fx.app.join(portable_docs::NEXT_DIR);
        std::fs::write(next.join("user.txt"), b"not staged").expect("user file");
        remove_staged_exes(&fx.app, "AeroFTP.exe");
        run(&fx, &runnable(&script));
        assert_eq!(names_in(&next), vec!["user.txt".to_string()]);
    }

    /// An update without documents stages no batch, so its failed swap
    /// deletes nothing at the batch's name: a user's folder there, with a
    /// README and no key, stays whole.
    #[test]
    fn a_failed_swap_without_documents_deletes_nothing_at_the_batch_name() {
        let mut fx = fixture();
        fx.staged.new_marker = None;
        let next = fx.app.join(portable_docs::NEXT_DIR);
        std::fs::create_dir(&next).expect("user folder");
        std::fs::write(next.join("README.txt"), b"my readme").expect("user readme");
        let script = script_for(&fx);
        assert!(
            !script.contains(DISCARD_DOCS_FLAG) && !script.contains(portable_docs::NEXT_DIR),
            "no cleanup of a batch nobody staged"
        );
        remove_staged_exes(&fx.app, "AeroFTP.exe");
        run(&fx, &runnable(&script));
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);
        assert_eq!(
            std::fs::read(next.join("README.txt")).expect("kept"),
            b"my readme"
        );
    }

    /// When only B's set-aside batch (`.aeroftp-pending-docs.prev`) remains
    /// after a failed later update's helper removed `NEXT_DIR` and `PENDING_DIR`
    /// is gone, the startup check still detects it and installs B's notices.
    #[test]
    fn startup_installs_a_set_aside_batch_when_only_prev_remains() {
        let fx = fixture();
        std::fs::write(fx.app.join("THIRD-PARTY-NOTICES.md"), b"old notices")
            .expect("installed notices");
        // Control: with no batch directory present, startup returns None
        // without hashing the running exe.
        assert_eq!(
            run_first_startup_pass(&fx.app, || panic!("no batch, no hash")),
            None
        );
        let b_notices = fx.root.path().join("b-notices.md");
        std::fs::write(&b_notices, b"notices of B").expect("b notices");
        let key_b = portable_docs::exe_key(&fx.current).expect("key b");
        portable_docs::stage_pending_docs(
            &fx.app,
            &fx.current,
            &[(&b_notices, "THIRD-PARTY-NOTICES.md")],
            "b",
        )
        .expect("stage b")
        .expect("token b");
        let prev = fx.app.join(portable_docs::PREV_DIR);
        std::fs::rename(fx.app.join(portable_docs::NEXT_DIR), &prev).expect("set aside to prev");
        assert!(!fx.app.join(portable_docs::PENDING_DIR).exists());
        assert!(!fx.app.join(portable_docs::NEXT_DIR).exists());
        let outcome = run_first_startup_pass(&fx.app, || Some(key_b.clone()))
            .expect("startup detects PREV_DIR");
        assert_eq!(
            outcome,
            (
                key_b,
                portable_docs::Pending::Docs(vec![(
                    "THIRD-PARTY-NOTICES.md",
                    portable_docs::Outcome::Installed
                )])
            )
        );
        assert_eq!(read(&fx, "THIRD-PARTY-NOTICES.md"), b"notices of B");
        assert!(!prev.exists());
    }

    /// A failed swap deletes the next batch only while it is the one this
    /// update staged: a batch another process staged there since, with
    /// another ownership token, stays whole.
    #[test]
    fn a_failed_swap_keeps_a_batch_another_update_staged_since() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let script = script_for(&fx);
        let next = fx.app.join(portable_docs::NEXT_DIR);
        let own_token =
            std::fs::read_to_string(next.join(portable_docs::STAGING_ID_FILE)).expect("token");
        assert!(
            script.contains(&format!("{DISCARD_DOCS_FLAG} {own_token}")),
            "{script}"
        );
        let other_key = "ab".repeat(32);
        let other_token = "ef".repeat(16);
        std::fs::write(next.join(portable_docs::KEY_FILE), &other_key).expect("other key");
        std::fs::write(next.join(portable_docs::STAGING_ID_FILE), &other_token)
            .expect("other token");
        std::fs::write(next.join("README.txt"), b"other readme").expect("other readme");
        remove_staged_exes(&fx.app, "AeroFTP.exe");
        run(&fx, &runnable(&script));
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);
        assert_eq!(
            std::fs::read_to_string(next.join(portable_docs::KEY_FILE)).expect("kept"),
            other_key
        );
        assert_eq!(
            std::fs::read(next.join("README.txt")).expect("kept"),
            b"other readme"
        );
    }

    /// The failed-swap cleanup runs under the same batch mutex as staging:
    /// deterministically observe the real unbounded discard time out internally
    /// on the held Windows batch mutex (no separate probe or fixed sleep), publish
    /// a replacement batch while still holding the lock, assert cleanup
    /// completes only after releasing the lock, and verify the replacement
    /// batch survives. Control: an unblocked failed swap with no replacement
    /// acquires the lock immediately without timing out and removes the batch.
    #[test]
    fn a_failed_swap_that_races_with_a_newer_staging_keeps_the_replacement_batch() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let script = script_for(&fx);
        let next = fx.app.join(portable_docs::NEXT_DIR);
        remove_staged_exes(&fx.app, "AeroFTP.exe");
        let lines = runnable(&script);
        let blocked = fx.root.path().join("discard-blocked.marker");
        let done = fx.root.path().join("discard-done.marker");
        let lock = portable_docs::lock_batches(&fx.app).expect("hold batch lock");
        let script_path = fx.root.path().join("race-helper.cmd");
        std::fs::write(&script_path, lines.concat()).expect("write script");
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "call"])
            .arg(&script_path)
            .env("AEROFTP_TEST_DISCARD_LOCK_TIMEOUT", &blocked)
            .env(CHILD_DISCARD_DONE, &done)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn helper");
        // Wait until the real unbounded `discard_pending_docs` observes a
        // TimedOut lock attempt on the held Windows batch mutex. A lock-bypassing
        // implementation never writes `blocked` and exits, failing here.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !blocked.exists() {
            assert!(
                child.try_wait().expect("poll").is_none() || blocked.exists(),
                "discard helper exited without blocking on the held batch mutex"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "helper never observed a batch mutex timeout in --discard-pending-docs"
            );
            std::thread::yield_now();
        }
        assert!(
            !done.exists() && child.try_wait().expect("poll").is_none(),
            "discard step must stay blocked while the batch mutex is held"
        );
        assert!(
            next.join("README.txt").is_file(),
            "staged batch must remain intact while discard is blocked on the mutex"
        );
        // Publish a replacement batch while still holding the lock.
        let other_key = "cd".repeat(32);
        let other_token = "ef".repeat(16);
        std::fs::write(next.join(portable_docs::KEY_FILE), &other_key).expect("replacement key");
        std::fs::write(next.join(portable_docs::STAGING_ID_FILE), &other_token)
            .expect("replacement token");
        std::fs::write(next.join("README.txt"), b"replacement readme").expect("replacement readme");
        assert!(
            !done.exists(),
            "discard step must remain blocked until the mutex is released"
        );
        drop(lock);
        let _ = child.wait().expect("helper finishes");
        assert!(done.exists(), "discard step completes after lock release");
        assert_eq!(
            std::fs::read_to_string(next.join(portable_docs::KEY_FILE)).expect("kept"),
            other_key
        );
        assert_eq!(
            std::fs::read(next.join("README.txt")).expect("kept"),
            b"replacement readme"
        );
        // Control: when no lock/replacement intervenes, the same unbounded
        // discard acquires the lock without timing out, removes the batch,
        // and writes `done`.
        let mut fx2 = fixture();
        with_docs(&mut fx2, |_| true);
        let script2 = script_for(&fx2);
        let blocked2 = fx2.root.path().join("discard-blocked-ctrl.marker");
        let done2 = fx2.root.path().join("discard-done-ctrl.marker");
        remove_staged_exes(&fx2.app, "AeroFTP.exe");
        run_env(
            &fx2,
            &runnable(&script2),
            &[
                (
                    "AEROFTP_TEST_DISCARD_LOCK_TIMEOUT",
                    &blocked2.to_string_lossy(),
                ),
                (CHILD_DISCARD_DONE, &done2.to_string_lossy()),
            ],
        );
        assert!(!blocked2.exists() && done2.exists());
        assert!(!fx2.app.join(portable_docs::NEXT_DIR).exists());
    }

    #[test]
    fn discard_pending_docs_arg_parses_only_valid_hex_keys() {
        let key = "0123456789abcdef".repeat(4);
        assert_eq!(
            discard_pending_docs_arg(&[
                "AeroFTP.exe".into(),
                DISCARD_DOCS_FLAG.into(),
                key.clone()
            ]),
            Some(key.as_str())
        );
        assert_eq!(
            discard_pending_docs_arg(&["AeroFTP.exe".into(), DISCARD_DOCS_FLAG.into()]),
            None
        );
        assert_eq!(
            discard_pending_docs_arg(&[
                "AeroFTP.exe".into(),
                DISCARD_DOCS_FLAG.into(),
                "not-hex!".into()
            ]),
            None
        );
    }

    #[test]
    fn a_failed_swap_never_deletes_inside_a_folder_named_like_a_document() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let script = script_for(&fx);
        let next = fx.app.join(portable_docs::NEXT_DIR);
        // README.txt is someone's folder, with a file of its own.
        let folder = next.join("README.txt");
        std::fs::remove_file(&folder).expect("staged readme");
        std::fs::create_dir(&folder).expect("folder");
        std::fs::write(folder.join("sentinel.txt"), b"mine").expect("sentinel");
        remove_staged_exes(&fx.app, "AeroFTP.exe");
        run(&fx, &runnable(&script));
        assert_eq!(
            std::fs::read(folder.join("sentinel.txt")).expect("kept"),
            b"mine"
        );
        // The staged files themselves are gone; the folder stays untouched,
        // and the batch keeps its key because a named document slot was not removed.
        assert!(!next.join("portable.marker").exists());
        assert!(!next.join("LICENSE.txt").exists());
        assert!(!next.join("THIRD-PARTY-NOTICES.md").exists());
        assert!(folder.is_dir());
    }

    #[test]
    fn an_update_whose_documents_cannot_be_staged_stops_before_the_swap() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        // A folder of someone else's where the next batch is published:
        // staging cannot finish, and that folder is not emptied to finish it.
        let next = fx.app.join(portable_docs::NEXT_DIR);
        std::fs::create_dir(&next).expect("obstruction");
        std::fs::write(next.join("notes.txt"), b"not ours").expect("user file");
        // Named like a document a staging writes, but the user's.
        std::fs::write(next.join("README.txt"), b"my readme").expect("user file");
        let refused = stage_update(&fx.staged, &fx.current).expect_err("refused");
        assert!(refused.contains("the update is not applied"), "{refused}");
        // Nothing beside the installed exe, the obstruction untouched, the
        // documents of the update still where they were extracted.
        assert!(!has_staged_exe(&fx.app, "AeroFTP.exe"));
        assert_eq!(
            std::fs::read(next.join("notes.txt")).expect("kept"),
            b"not ours"
        );
        assert_eq!(
            std::fs::read(next.join("README.txt")).expect("kept"),
            b"my readme"
        );
        assert!(fx.staged.new_readme.as_deref().is_some_and(Path::is_file));
        // Without the obstruction the same update stages its documents.
        std::fs::remove_file(next.join("notes.txt")).expect("cleared");
        std::fs::remove_file(next.join("README.txt")).expect("cleared");
        std::fs::remove_dir(&next).expect("cleared");
        stage_update(&fx.staged, &fx.current).expect("staged");
        assert!(fx
            .app
            .join(portable_docs::NEXT_DIR)
            .join("README.txt")
            .is_file());
    }

    /// The running exe B's notices wait in the next batch (an editor held an
    /// older exe's current batch when B started). A later update C whose
    /// companion staging fails leaves that batch: it is B's, not C's, and B
    /// still installs it.
    #[test]
    fn a_failed_companion_staging_keeps_the_next_batch_of_the_running_exe() {
        let mut fx = fixture();
        with_cli(&fx);
        with_docs(&mut fx, |_| true);
        let running_notices = fx.root.path().join("running-notices-next.md");
        std::fs::write(&running_notices, b"running exe's notices").expect("pending notices");
        portable_docs::stage_pending_docs(
            &fx.app,
            &fx.current,
            &[(&running_notices, "THIRD-PARTY-NOTICES.md")],
            "running-next",
        )
        .expect("stage running batch");
        let next = fx.app.join(portable_docs::NEXT_DIR);
        let own_key = portable_docs::exe_key(&fx.current).expect("key");
        let attempt = "blocker01";
        let blocker = beside_path(&fx.app.join("aeroftp-dispatch.exe"), attempt);
        std::fs::create_dir(&blocker).expect("blocker");
        let refused =
            stage_update_with(&fx.staged, &fx.current, attempt, None).expect_err("refused");
        assert!(refused.contains("aeroftp-dispatch.exe"), "{refused}");
        assert_eq!(
            std::fs::read(next.join("THIRD-PARTY-NOTICES.md")).expect("kept"),
            b"running exe's notices"
        );
        assert!(matches!(
            portable_docs::install_pending_docs(&fx.app, &own_key, |from, to| std::fs::rename(
                from, to
            )),
            portable_docs::Pending::Docs(_)
        ));
        assert_eq!(
            std::fs::read(fx.app.join("THIRD-PARTY-NOTICES.md")).expect("installed"),
            b"running exe's notices"
        );
    }

    /// An update whose CLI staging fails, before the helper, leaves the
    /// documents the running exe still has pending, and its next start
    /// installs them.
    #[test]
    fn a_failed_cli_staging_keeps_the_running_exe_s_pending_notices() {
        let mut fx = fixture();
        with_cli(&fx);
        with_docs(&mut fx, |_| true);
        let running_notices = fx.root.path().join("running-notices-cur.md");
        std::fs::write(&running_notices, b"running exe's notices").expect("pending notices");
        portable_docs::stage_pending_docs(
            &fx.app,
            &fx.current,
            &[(&running_notices, "THIRD-PARTY-NOTICES.md")],
            "running-cur",
        )
        .expect("stage running batch");
        std::fs::rename(
            fx.app.join(portable_docs::NEXT_DIR),
            fx.app.join(portable_docs::PENDING_DIR),
        )
        .expect("promote running batch to current");
        let own_key = portable_docs::exe_key(&fx.current).expect("key");
        // A folder at a staged name: the CLI exe cannot be staged.
        let attempt = "blocker01";
        let blocker = beside_path(&fx.app.join("aeroftp-dispatch.exe"), attempt);
        std::fs::create_dir(&blocker).expect("blocker");
        let refused =
            stage_update_with(&fx.staged, &fx.current, attempt, None).expect_err("refused");
        assert!(refused.contains("aeroftp-dispatch.exe"), "{refused}");
        assert!(!fx.app.join(portable_docs::NEXT_DIR).exists());
        assert_eq!(
            portable_docs::install_pending_docs(&fx.app, &own_key, |from, to| std::fs::rename(
                from, to
            )),
            portable_docs::Pending::Docs(vec![(
                "THIRD-PARTY-NOTICES.md",
                portable_docs::Outcome::Installed
            )])
        );
        assert_eq!(
            read(&fx, "THIRD-PARTY-NOTICES.md"),
            b"running exe's notices"
        );
    }

    /// The notices of the CI ZIP are staged with the README and the LICENSE.
    #[test]
    fn staging_picks_the_third_party_notices_from_the_ci_zip() {
        let root = tempfile::tempdir().expect("temp dir");
        let zip_path = portable_zip(root.path(), &CI_ZIP_ENTRIES);
        let staged = stage_portable_artifact(&zip_path, OsStr::new("AeroFTP.exe"), root.path())
            .expect("staged");
        let notices = staged.new_notices.clone().expect("notices staged");
        assert_eq!(std::fs::read(&notices).expect("notices"), b"notices");
        let _ = std::fs::remove_dir_all(&staged.stage_dir);
    }

    /// Every line of the helper ends in CRLF. With LF only, cmd missed the
    /// `replace_done` label for some folder-name lengths, the tempfile one
    /// among them, and stopped after the app swap.
    #[test]
    fn the_helper_script_ends_every_line_with_crlf() {
        let fx = fixture();
        with_cli(&fx);
        let script = script_for(&fx);
        let bare_lf = script
            .match_indices('\n')
            .filter(|(i, _)| *i == 0 || script.as_bytes()[i - 1] != b'\r')
            .count();
        assert_eq!(bare_lf, 0);
        assert!(script.ends_with("\r\n"));
    }

    /// Holds a file the way a running exe is held for this purpose: a handle
    /// that does not share delete refuses a replace, as a mapped image does.
    fn hold(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .expect("hold")
    }

    /// The old process never lets go of its exe. The helper gives up with the
    /// old app exe where it was, leaves the CLI exes at the same old version,
    /// and removes every staged copy, the download with its sidecar, the
    /// stage and itself, as an update that went through does.
    #[test]
    fn a_failed_app_swap_leaves_every_exe_as_it_was() {
        let fx = fixture();
        with_cli(&fx);
        std::fs::write(sigstore_sidecar(&fx.zip), b"{}").expect("sidecar");
        let script = script_for(&fx);
        let held = hold(&fx.current);
        run(&fx, &runnable(&script));
        drop(held);
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);
        assert_eq!(read(&fx, "aeroftp-cli.exe"), b"old cli");
        assert_eq!(read(&fx, "aeroftp-dispatch.exe"), b"old dispatch");
        assert_eq!(
            names_in(&fx.app),
            with_handoff_lock(THREE_EXES.map(String::from).to_vec())
        );
        assert!(!fx.zip.exists(), "the download is left");
        assert!(!sigstore_sidecar(&fx.zip).exists(), "the sidecar is left");
        assert!(!fx.staged.stage_dir.exists(), "the stage is left");
        assert!(
            !fx.root.path().join("helper.cmd").exists(),
            "the script is left"
        );
    }

    /// A failure before the helper runs (here a CLI exe that cannot be
    /// staged) leaves nothing of the update: no staged copy next to the
    /// installed exes, no stage or script in the work dir, no download.
    #[test]
    fn a_failed_preparation_leaves_no_trace() {
        let root = tempfile::tempdir().expect("temp dir");
        let work = root.path().join("work");
        let app = root.path().join("app");
        std::fs::create_dir_all(&work).expect("work dir");
        std::fs::create_dir_all(&app).expect("app dir");
        let current = app.join("AeroFTP.exe");
        std::fs::write(&current, OLD_EXE).expect("old exe");
        for (name, old, _) in CLI_FILES {
            std::fs::write(app.join(name), old).expect("installed cli");
        }
        let zip = portable_zip(root.path(), &BRIDGE_ZIP_ENTRIES);
        std::fs::write(sigstore_sidecar(&zip), b"{}").expect("sidecar");
        // A folder at a staged name: it cannot be cleared or created.
        let attempt = "blocker03";
        let blocker = beside_path(&app.join("aeroftp-dispatch.exe"), attempt);
        std::fs::create_dir(&blocker).expect("blocker");

        let refused = prepare_portable_with(&zip, &current, &work, None, attempt)
            .err()
            .expect("refused");
        assert!(refused.contains("aeroftp-dispatch.exe"), "{refused}");
        std::fs::remove_dir(&blocker).expect("blocker");
        assert_eq!(
            names_in(&app),
            with_handoff_lock(THREE_EXES.map(String::from).to_vec())
        );
        assert_eq!(std::fs::read(&current).expect("exe"), OLD_EXE);
        assert_eq!(names_in(&work), Vec::<String>::new());
        assert!(!zip.exists(), "the download is left");
        assert!(!sigstore_sidecar(&zip).exists(), "the sidecar is left");
    }

    /// The staged copy is whole, sits next to the exe, and staging does not
    /// touch the exe at the launch path. A copy a stopped update left at the
    /// staged name is replaced, not appended to or reused.
    #[test]
    fn staging_copies_the_whole_exe_beside_the_old_one() {
        let fx = fixture();
        let attempt = "stage01";
        std::fs::write(
            beside_path(&fx.current, attempt),
            b"a much longer stale copy",
        )
        .expect("stale");
        let staged = stage_beside(&fx.staged.new_exe, &fx.current, attempt).expect("staged");
        assert_eq!(staged, fx.app.join(format!("AeroFTP.exe.{attempt}.new")));
        assert_eq!(std::fs::read(&staged).expect("staged"), NEW_EXE);
        assert_eq!(std::fs::read(&fx.current).expect("exe"), OLD_EXE);
    }

    /// The portable ZIP the CI builds (build.yml, "Create Windows portable
    /// ZIP") holds the app and, since #340, the two CLI exes. NTFS lists a
    /// folder in upcased name order and `-` sorts before `.`, so
    /// `aeroftp-cli.exe` comes before `AeroFTP.exe`.
    #[test]
    fn the_update_takes_the_app_exe_from_a_zip_that_also_holds_the_cli() {
        let root = tempfile::tempdir().expect("temp dir");
        let zip_path = portable_zip(root.path(), &CI_ZIP_ENTRIES);
        let staged = stage_portable_artifact(&zip_path, OsStr::new("AeroFTP.exe"), root.path())
            .expect("staged");
        let _ = std::fs::remove_dir_all(&staged.stage_dir);
        assert_eq!(
            staged.new_exe.file_name().and_then(|n| n.to_str()),
            Some("AeroFTP.exe")
        );
    }

    /// The bridge: from the ZIP the CI builds now, the updater of 4.0.8 to
    /// 4.2.4 takes `aeroftp-app.exe`, which is the app, while this one takes
    /// `AeroFTP.exe` by name. Without the copy the old one took the CLI.
    #[test]
    fn the_old_updater_takes_the_bridge_copy_and_this_one_the_app_by_name() {
        let root = tempfile::tempdir().expect("temp dir");

        let before = portable_zip(root.path(), &CI_ZIP_ENTRIES);
        let staged = stage_portable_artifact(&before, OsStr::new("AeroFTP.exe"), root.path())
            .expect("staged");
        let old_pick = first_exe_as_before(&staged.stage_dir);
        let _ = std::fs::remove_dir_all(&staged.stage_dir);
        assert_eq!(
            old_pick.file_name().and_then(|n| n.to_str()),
            Some("aeroftp-cli.exe")
        );

        let bridged = portable_zip(root.path(), &BRIDGE_ZIP_ENTRIES);
        let staged = stage_portable_artifact(&bridged, OsStr::new("AeroFTP.exe"), root.path())
            .expect("staged");
        let old_pick = first_exe_as_before(&staged.stage_dir);
        let old_content = std::fs::read(&old_pick).expect("old pick");
        let _ = std::fs::remove_dir_all(&staged.stage_dir);
        assert_eq!(
            old_pick.file_name().and_then(|n| n.to_str()),
            Some("aeroftp-app.exe")
        );
        assert_eq!(old_content, NEW_EXE);
        assert_eq!(
            staged.new_exe.file_name().and_then(|n| n.to_str()),
            Some("AeroFTP.exe")
        );
    }

    /// A folder without the bridge copy does not get one: the helper does
    /// not stage or install `aeroftp-app.exe` there.
    #[test]
    fn the_bridge_copy_is_not_installed_where_it_was_not() {
        let fx = fixture();
        with_cli(&fx);
        std::fs::write(fx.staged.stage_dir.join("aeroftp-app.exe"), NEW_EXE).expect("bridge");
        let script = script_for(&fx);
        assert!(!script.contains("aeroftp-app"), "{script}");
        run(&fx, &runnable(&script));
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
        // The helper leaves the marker in the next batch; the new app's
        // start installs it.
        assert!(
            fx.app
                .join(portable_docs::NEXT_DIR)
                .join("portable.marker")
                .is_file(),
            "the marker waits for the start"
        );
        assert!(!fx.app.join("portable.marker").exists());
        start_new_app(&fx);
        let mut expected: Vec<String> = THREE_EXES.iter().map(|n| n.to_string()).collect();
        expected.push("portable.marker".to_string());
        assert_eq!(names_in(&fx.app), with_handoff_lock(expected));
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
    }

    /// A folder extracted by hand from the bridged ZIP has `aeroftp-app.exe`.
    /// Updates keep it at the version of the app, after the app swap, and
    /// when it is the running exe the same goes for `AeroFTP.exe`.
    #[test]
    fn a_bridge_copy_extracted_by_hand_is_kept_current() {
        let fx = fixture();
        with_cli(&fx);
        std::fs::write(fx.app.join("aeroftp-app.exe"), OLD_EXE).expect("installed bridge");
        std::fs::write(fx.staged.stage_dir.join("aeroftp-app.exe"), NEW_EXE).expect("bridge");
        let script = script_for(&fx);
        run(&fx, &runnable(&script));
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
        assert_eq!(read(&fx, "aeroftp-app.exe"), NEW_EXE);
        assert!(!has_staged_exe(&fx.app, "aeroftp-app.exe"));

        let running_bridge = companion_exes(&fx.app.join("aeroftp-app.exe"));
        assert!(
            running_bridge.contains(&"AeroFTP.exe"),
            "{running_bridge:?}"
        );
        assert!(
            !running_bridge.contains(&"aeroftp-app.exe"),
            "{running_bridge:?}"
        );
    }

    /// The running exe's name is matched without case, as Windows does.
    /// A ZIP without it is refused, and its extraction is removed.
    #[test]
    fn the_app_exe_is_found_by_the_running_name_or_the_update_is_refused() {
        let root = tempfile::tempdir().expect("temp dir");
        let zip_path = portable_zip(root.path(), &CI_ZIP_ENTRIES);
        let staged = stage_portable_artifact(&zip_path, OsStr::new("aeroftp.EXE"), root.path())
            .expect("staged");
        let new_exe = std::fs::read(&staged.new_exe).expect("new exe");
        let _ = std::fs::remove_dir_all(&staged.stage_dir);
        assert_eq!(new_exe, NEW_EXE);

        let without_app = portable_zip(root.path(), &CI_ZIP_ENTRIES[1..]);
        let refused = stage_portable_artifact(&without_app, OsStr::new("AeroFTP.exe"), root.path())
            .err()
            .expect("refused");
        assert!(refused.contains("AeroFTP.exe"), "{refused}");
        let stages: Vec<String> = names_in(root.path())
            .into_iter()
            .filter(|name| name.starts_with("aeroftp-update-stage-"))
            .collect();
        assert!(stages.is_empty(), "{stages:?}");
    }

    /// A CLI exe held open (a mount still running) keeps the installed one,
    /// whole, with no staged copy beside it, and the app log says so. The app
    /// exe and the other CLI exe are still replaced.
    #[test]
    fn a_cli_exe_in_use_keeps_the_installed_one_and_the_log_says_so() {
        let fx = fixture();
        with_cli(&fx);
        let script = script_for(&fx);
        let held = hold(&fx.app.join("aeroftp-cli.exe"));
        run(&fx, &runnable(&script));
        drop(held);
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
        assert_eq!(read(&fx, "aeroftp-cli.exe"), b"old cli");
        assert_eq!(read(&fx, "aeroftp-dispatch.exe"), b"new dispatch");
        assert!(!has_staged_exe(&fx.app, "aeroftp-cli.exe"));
        let log = std::fs::read_to_string(&fx.log).expect("log");
        assert_eq!(
            log.trim_end(),
            "[windows_update_helper][WARN] portable update: aeroftp-cli.exe is in use, kept the installed one"
        );
    }

    /// The app log held without sharing refuses the helper's line. The helper
    /// still runs to its end, with the exit code of the same run with the log
    /// free: the other exes are replaced, the marker copied and the stage
    /// removed.
    #[test]
    fn a_log_that_cannot_be_written_does_not_stop_the_helper() {
        use std::os::windows::fs::OpenOptionsExt;
        let free = fixture();
        with_cli(&free);
        let script = script_for(&free);
        let held_cli = hold(&free.app.join("aeroftp-cli.exe"));
        let free_status = run(&free, &runnable(&script));
        drop(held_cli);
        assert!(std::fs::read_to_string(&free.log)
            .expect("log")
            .contains("aeroftp-cli.exe is in use"));

        let fx = fixture();
        with_cli(&fx);
        std::fs::write(&fx.log, b"").expect("log");
        let script = script_for(&fx);
        let held_cli = hold(&fx.app.join("aeroftp-cli.exe"));
        let held_log = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&fx.log)
            .expect("hold the log");
        let status = run(&fx, &runnable(&script));
        drop(held_log);
        drop(held_cli);
        assert_eq!(status.code(), free_status.code());
        assert_eq!(read(&fx, "aeroftp-cli.exe"), b"old cli");
        assert_eq!(read(&fx, "aeroftp-dispatch.exe"), b"new dispatch");
        assert!(!fx.staged.stage_dir.exists());
        assert_eq!(std::fs::read(&fx.log).expect("log"), b"");
        // The helper leaves the marker in the next batch; the new app's
        // start installs it.
        assert!(
            fx.app
                .join(portable_docs::NEXT_DIR)
                .join("portable.marker")
                .is_file(),
            "the marker waits for the start"
        );
        assert!(!fx.app.join("portable.marker").exists());
        start_new_app(&fx);
        assert_eq!(read(&fx, "portable.marker"), b"portable");
    }

    /// An update without the CLI exes leaves the installed ones alone.
    #[test]
    fn an_update_without_the_cli_leaves_the_installed_cli() {
        let fx = fixture();
        with_cli(&fx);
        for (name, _, _) in CLI_FILES {
            std::fs::remove_file(fx.staged.stage_dir.join(name)).expect("rm");
        }
        let script = script_for(&fx);
        assert!(!script.contains("aeroftp-cli"), "{script}");
        run(&fx, &runnable(&script));
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
        assert_eq!(read(&fx, "aeroftp-cli.exe"), b"old cli");
        assert_eq!(read(&fx, "aeroftp-dispatch.exe"), b"old dispatch");
    }

    /// A CLI exe that cannot be staged stops the update before the helper
    /// exists, with every copy staged so far removed: one version or none.
    #[test]
    fn a_cli_exe_that_cannot_be_staged_stops_the_update() {
        let fx = fixture();
        with_cli(&fx);
        // A folder at the staged name: it cannot be cleared or created.
        let attempt = "blocker01";
        let blocker = beside_path(&fx.app.join("aeroftp-dispatch.exe"), attempt);
        std::fs::create_dir(&blocker).expect("blocker");
        let refused =
            stage_update_with(&fx.staged, &fx.current, attempt, None).expect_err("refused");
        assert!(refused.contains("aeroftp-dispatch.exe"), "{refused}");
        std::fs::remove_dir(&blocker).expect("blocker");
        assert_eq!(
            names_in(&fx.app),
            with_handoff_lock(THREE_EXES.map(String::from).to_vec())
        );
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);
    }

    #[test]
    fn startup_retry_worker_retries_exe_key_reads_within_shared_budget() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let _ = script_for(&fx);
        let new_key = portable_docs::exe_key(&fx.staged.new_exe).expect("new key");
        let attempts = std::cell::Cell::new(0u32);
        let sleeps = std::cell::Cell::new(0u32);
        let outcome = run_startup_retry_worker(
            &fx.app,
            None,
            5,
            Duration::from_millis(1),
            || {
                let n = attempts.get() + 1;
                attempts.set(n);
                if n <= 2 {
                    None
                } else {
                    Some(new_key.clone())
                }
            },
            |from, to| std::fs::rename(from, to),
            |_| sleeps.set(sleeps.get() + 1),
        )
        .expect("worker installs once exe key becomes readable");
        assert_eq!(attempts.get(), 3);
        assert_eq!(sleeps.get(), 2);
        assert!(
            matches!(&outcome, portable_docs::Pending::Docs(docs) if docs.contains(&("README.txt", portable_docs::Outcome::Installed))),
            "{outcome:?}"
        );
        assert_eq!(read(&fx, "README.txt"), b"new readme");

        // Control: when hashing never succeeds within the budget, returns None.
        let fx2 = fixture();
        let failed_attempts = std::cell::Cell::new(0u32);
        let res = run_startup_retry_worker(
            &fx2.app,
            None,
            3,
            Duration::from_millis(1),
            || {
                failed_attempts.set(failed_attempts.get() + 1);
                None
            },
            |from, to| std::fs::rename(from, to),
            |_| {},
        );
        assert!(res.is_none());
        assert_eq!(failed_attempts.get(), 4);

        // Control: when the first pass already succeeded, own_key is not re-read.
        let mut fx3 = fixture();
        with_docs(&mut fx3, |_| true);
        let _ = script_for(&fx3);
        let key3 = portable_docs::exe_key(&fx3.staged.new_exe).expect("key 3");
        let first = run_first_startup_pass(&fx3.app, || Some(key3.clone()));
        assert!(first.is_some());
        let extra_reads = std::cell::Cell::new(0u32);
        let out3 = run_startup_retry_worker(
            &fx3.app,
            first,
            5,
            Duration::from_millis(1),
            || {
                extra_reads.set(extra_reads.get() + 1);
                Some(key3.clone())
            },
            |from, to| std::fs::rename(from, to),
            |_| {},
        )
        .expect("immediate pass");
        assert_eq!(extra_reads.get(), 0);
        assert!(
            matches!(&out3, portable_docs::Pending::Docs(docs) if docs.contains(&("README.txt", portable_docs::Outcome::Installed))),
            "{out3:?}"
        );
    }

    #[test]
    fn a_failed_stage_leaves_the_old_exe_and_no_staged_copy() {
        let fx = fixture();
        let missing = fx.staged.stage_dir.join("not-extracted.exe");
        assert!(stage_beside(&missing, &fx.current, "missing01").is_err());
        assert_eq!(std::fs::read(&fx.current).expect("exe"), OLD_EXE);
        assert_eq!(names_in(&fx.app), vec!["AeroFTP.exe".to_string()]);
    }

    /// Executable sidecars are bound to the update attempt: while helper B is
    /// waiting to swap, a concurrent attempt C that writes its own attempt
    /// sidecars and then times out on the document lock removes only C's app
    /// and companion sidecars; B installs only B's executable and companions,
    /// and once the lock is released a subsequent `stage_update` succeeds.
    #[test]
    fn attempt_bound_sidecars_prevent_concurrent_attempt_from_hijacking_waiting_helper() {
        let mut fx_b = fixture();
        with_cli(&fx_b);
        with_docs(&mut fx_b, |_| true);
        std::fs::write(&fx_b.staged.new_exe, b"exe-from-attempt-B").expect("exe B");
        std::fs::write(fx_b.staged.stage_dir.join("aeroftp-cli.exe"), b"cli-B").expect("cli B");
        std::fs::write(
            fx_b.staged.stage_dir.join("aeroftp-dispatch.exe"),
            b"dispatch-B",
        )
        .expect("dispatch B");

        let attempt_b = "aaaa1111bbbb2222";
        let (script_b, staged_b) = script_for_attempt(&fx_b, attempt_b);
        assert!(beside_path(&fx_b.current, attempt_b).is_file());

        // Prepare attempt C targeting the same installation folder.
        let stage_c_dir = fx_b.root.path().join("stage-c");
        std::fs::create_dir_all(&stage_c_dir).expect("stage c");
        let new_exe_c = stage_c_dir.join("AeroFTP.exe");
        let readme_c = stage_c_dir.join("README.txt");
        std::fs::write(&new_exe_c, b"exe-from-attempt-C").expect("exe C");
        std::fs::write(stage_c_dir.join("aeroftp-cli.exe"), b"cli-C").expect("cli C");
        std::fs::write(stage_c_dir.join("aeroftp-dispatch.exe"), b"dispatch-C")
            .expect("dispatch C");
        std::fs::write(&readme_c, b"readme C").expect("readme C");
        let staged_c = StagedPortable {
            new_exe: new_exe_c,
            new_marker: None,
            new_readme: Some(readme_c),
            new_license: None,
            new_notices: None,
            stage_dir: stage_c_dir,
        };

        // 1. While attempt B holds the exclusive update handoff lock (e.g.
        //    during preparation or handed to its detached helper), attempt C
        //    is rejected immediately without writing any sidecars or retiring
        //    B's staged documents.
        let handoff_err = stage_update_with(
            &staged_c,
            &fx_b.current,
            "cccc3333dddd4444",
            Some(Duration::from_millis(80)),
        )
        .expect_err("concurrent attempt C must be blocked by B's handoff lock");
        assert!(handoff_err.contains("already in progress"), "{handoff_err}");
        assert!(beside_path(&fx_b.current, attempt_b).is_file());
        assert!(fx_b.app.join(portable_docs::NEXT_DIR).is_dir());

        // Release B's handoff lock to also exercise the independent defense-in-depth
        // layer: even if C enters `stage_update_with` while the batch mutex is
        // held on a separate thread, attempt-scoped sidecars keep B's executable
        // isolated and C removes only C's app + companion sidecars on timeout.
        drop(staged_b);

        let app_dir_for_lock = fx_b.app.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _lock = portable_docs::lock_batches(&app_dir_for_lock).expect("lock");
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        locked_rx.recv().unwrap();

        let attempt_c = "cccc3333dddd4444";
        let err = stage_update_with(
            &staged_c,
            &fx_b.current,
            attempt_c,
            Some(Duration::from_millis(80)),
        )
        .expect_err("attempt C must time out while batch mutex is held");
        assert!(err.contains("the update is not applied"), "{err}");
        // Attempt C cleaned up its own app and companion sidecars, leaving B's intact.
        assert!(!beside_path(&fx_b.current, attempt_c).exists());
        assert!(!beside_path(&fx_b.app.join("aeroftp-cli.exe"), attempt_c).exists());
        assert!(!beside_path(&fx_b.app.join("aeroftp-dispatch.exe"), attempt_c).exists());
        assert!(beside_path(&fx_b.current, attempt_b).is_file());
        assert!(beside_path(&fx_b.app.join("aeroftp-cli.exe"), attempt_b).is_file());
        assert!(beside_path(&fx_b.app.join("aeroftp-dispatch.exe"), attempt_b).is_file());

        release_tx.send(()).unwrap();
        holder.join().unwrap();

        // Helper B swaps in ONLY B's executable and companions, never C's.
        run(&fx_b, &runnable(&script_b));
        assert_eq!(read(&fx_b, "AeroFTP.exe"), b"exe-from-attempt-B");
        assert_eq!(read(&fx_b, "aeroftp-cli.exe"), b"cli-B");
        assert_eq!(read(&fx_b, "aeroftp-dispatch.exe"), b"dispatch-B");

        // Control: after lock release, a subsequent `stage_update` for C succeeds.
        let ok_c = stage_update_with(
            &staged_c,
            &fx_b.current,
            "eeee5555ffff6666",
            Some(Duration::from_secs(2)),
        )
        .expect("stage_update succeeds once lock is released");
        assert!(beside_path(&fx_b.current, &ok_c.attempt_id).is_file());
        assert!(beside_path(&fx_b.app.join("aeroftp-cli.exe"), &ok_c.attempt_id).is_file());
        discard_staged(
            &fx_b.current,
            &ok_c.attempt_id,
            &ok_c.cli,
            ok_c.docs_key.as_deref(),
        );
    }

    /// On helper write/launch failure after publication, `discard_staged` bounds
    /// its wait on the batch mutex so independent cleanup (attempt sidecars,
    /// stage dir, helper script, download ZIP) finishes promptly without hanging,
    /// and persists a token-scoped cancellation so releasing the lock discards
    /// the failed batch on the next locked pass without installing it.
    /// Control: when the lock is free, the matching batch is removed immediately.
    #[test]
    fn discard_staged_bounds_doc_cleanup_wait_when_batch_lock_is_held() {
        let root = tempfile::tempdir().expect("temp dir");
        let work = root.path().join("work");
        let app = root.path().join("app");
        std::fs::create_dir_all(&work).expect("work");
        std::fs::create_dir_all(&app).expect("app");
        let current = app.join("AeroFTP.exe");
        std::fs::write(&current, OLD_EXE).expect("old exe");
        for (name, old, _) in CLI_FILES {
            std::fs::write(app.join(name), old).expect("cli");
        }
        let zip = portable_zip(root.path(), &CI_ZIP_ENTRIES);
        std::fs::write(sigstore_sidecar(&zip), b"{}").expect("sidecar");
        let prepared = prepare_portable(&zip, &current, &work, None).expect("prepared");
        let staged_new_key = std::fs::read_to_string(
            app.join(portable_docs::NEXT_DIR)
                .join(portable_docs::KEY_FILE),
        )
        .expect("staged key");
        assert!(prepared.docs_key.is_some());
        assert!(app.join(portable_docs::NEXT_DIR).is_dir());

        // Hold the batch mutex on a separate thread.
        let app_for_lock = app.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _lock = portable_docs::lock_batches(&app_for_lock).expect("lock");
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        locked_rx.recv().unwrap();

        // Run `discard_within` on a worker thread and wait via `recv_timeout`
        // so a regression to an unbounded wait fails cleanly rather than hanging
        // the test; always release `holder` before asserting/joining.
        let current_for_worker = current.clone();
        let zip_for_worker = zip.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let discard_worker = std::thread::spawn(move || {
            let cleaned = prepared.discard_within(
                &current_for_worker,
                &zip_for_worker,
                Some(Duration::from_millis(80)),
            );
            let _ = done_tx.send((
                cleaned,
                prepared.attempt_id,
                prepared.stage_dir,
                prepared.script,
            ));
        });
        let (docs_cleaned, attempt_id, stage_dir, script_path) =
            match done_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(res) => res,
                Err(e) => {
                    let _ = release_tx.send(());
                    let _ = holder.join();
                    let _ = discard_worker.join();
                    panic!("bounded discard hung while batch lock was held: {e:?}");
                }
            };
        discard_worker.join().unwrap();
        assert!(
            !docs_cleaned,
            "discard must report timeout when batch lock is held"
        );
        // Independent cleanup still completed while the batch stayed protected.
        assert!(!beside_path(&current, &attempt_id).exists());
        assert!(!has_staged_exe(&app, "aeroftp-cli.exe"));
        assert!(!stage_dir.exists());
        assert!(!script_path.exists());
        assert!(!zip.exists());
        assert!(!sigstore_sidecar(&zip).exists());
        assert!(app.join(portable_docs::NEXT_DIR).is_dir());

        release_tx.send(()).unwrap();
        holder.join().unwrap();

        // After the lock clears, the persisted token-scoped cancellation
        // removes the failed attempt's batch on the next locked pass without
        // installing its documents (even for a matching exe key).
        assert_eq!(
            portable_docs::install_pending_docs(&app, &staged_new_key, |from, to| {
                std::fs::rename(from, to)
            }),
            portable_docs::Pending::None
        );
        assert!(!app.join(portable_docs::NEXT_DIR).exists());
        assert!(!app.join("README.txt").exists());

        // Control: when the lock is free, discard removes the matching batch immediately.
        let zip2 = portable_zip(root.path(), &CI_ZIP_ENTRIES);
        let prepared2 = prepare_portable(&zip2, &current, &work, None).expect("prepared 2");
        assert!(prepared2.discard_within(&current, &zip2, Some(Duration::from_secs(2))));
        assert!(!beside_path(&current, &prepared2.attempt_id).exists());
        assert!(!app.join(portable_docs::NEXT_DIR).exists());
        assert!(!prepared2.stage_dir.exists());
        assert!(!prepared2.script.exists());
        assert!(!zip2.exists());
    }

    #[test]
    fn handoff_lock_preserves_a_preexisting_file_and_still_excludes_another_attempt() {
        let root = tempfile::tempdir().expect("temp dir");
        let app = root.path().join("app");
        std::fs::create_dir(&app).expect("app");
        let path = update_handoff_lock_path(&app);
        std::fs::write(&path, b"user sentinel").expect("sentinel");
        let lock = acquire_update_handoff_lock(&app).expect("acquire existing lock entry");
        let error = acquire_update_handoff_lock(&app).expect_err("concurrent acquisition");
        assert!(error.contains("already in progress"), "{error}");
        drop(lock);
        assert_eq!(std::fs::read(&path).expect("sentinel"), b"user sentinel");
    }

    /// A helper process a test drives. It is ended, with its inner swap
    /// process, and reaped when the test ends, whatever the test asserted, so
    /// a failed assertion never leaves one running with the installation
    /// lock.
    struct HelperProcess(std::process::Child);

    impl HelperProcess {
        /// Waits at most `within` for the helper to end by itself, else ends
        /// it. Its status, or `None` when it had to be ended.
        fn finish(&mut self, within: Duration) -> Option<std::process::ExitStatus> {
            let deadline = std::time::Instant::now() + within;
            loop {
                match self.0.try_wait() {
                    Ok(Some(status)) => return Some(status),
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    _ => {
                        self.end_tree();
                        return None;
                    }
                }
            }
        }

        /// Ends the helper and the processes it started (the inner swap holds
        /// the lock): `taskkill /T`, then `kill` for the helper itself.
        fn end_tree(&mut self) {
            let _ = std::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &self.0.id().to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Drop for HelperProcess {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                self.end_tree();
            }
        }
    }

    /// `run` without waiting: the helper's process, for the app's wait.
    fn spawn_script(fx: &Fixture, lines: &[String]) -> HelperProcess {
        let script = fx.root.path().join("helper.cmd");
        std::fs::write(&script, lines.concat()).expect("write script");
        HelperProcess(
            std::process::Command::new("cmd.exe")
                .args(["/D", "/C", "call"])
                .arg(&script)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn helper"),
        )
    }

    /// The app's wait on a spawned helper, then the helper's end: the outcome
    /// the app reports and the helper's exit status, both read before any
    /// assertion.
    fn app_waits_for(
        helper: &mut HelperProcess,
        work_dir: &Path,
        attempt_id: &str,
    ) -> (HelperAcceptance, Option<std::process::ExitStatus>) {
        let outcome = await_helper_acceptance(
            &mut helper.0,
            &helper_ack_path(work_dir, attempt_id),
            &helper_decision_path(work_dir, attempt_id),
            Duration::from_secs(60),
        );
        // Every wait of the helper is bounded: past this, it is ended.
        let status = helper.finish(Duration::from_secs(120));
        (outcome, status)
    }

    #[test]
    fn helper_rejected_by_held_handoff_lock_cleans_its_attempt() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let (script, staged) = script_for_attempt(&fx, "handoffheld01");
        drop(staged);
        let ack = helper_ack_path(fx.root.path(), "handoffheld01");
        let decision = helper_decision_path(fx.root.path(), "handoffheld01");
        let relaunched = fx.root.path().join("relaunched.marker");
        let lock = acquire_update_handoff_lock(&fx.app).expect("hold handoff lock");
        // The app's wait is the caller's answer: a helper that cannot take
        // the lock ends without confirming, with the exit code that says so,
        // and the app reports another update and stays open. The relaunch,
        // which only the swap path reaches, is not made.
        let mut helper = spawn_script(
            &fx,
            &runnable_answered(&marking_relaunch(&script, &relaunched), AppAnswer::ByTheApp),
        );
        let (outcome, status) = app_waits_for(&mut helper, fx.root.path(), "handoffheld01");
        drop(lock);
        assert_eq!(outcome, HelperAcceptance::Busy);
        assert_eq!(status.and_then(|s| s.code()), Some(HELPER_EXIT_BUSY));
        assert!(
            !relaunched.exists(),
            "a helper rejected by the held handoff lock must not relaunch"
        );
        assert!(!ack.exists());
        assert!(!decision.exists());
        assert!(!has_staged_exe(&fx.app, "AeroFTP.exe"));
        assert!(!fx.app.join(portable_docs::NEXT_DIR).exists());
        assert!(!fx.staged.stage_dir.exists());
        assert!(!fx.zip.exists());
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);

        // Control: the same attempt with the lock free confirms and takes
        // the app's answer, so the app reports the restart; then it swaps and
        // relaunches, and removes the confirmation and the answer.
        let mut free = fixture();
        with_docs(&mut free, |_| true);
        let (script, staged) = script_for_attempt(&free, "handofffree01");
        drop(staged);
        let ack = helper_ack_path(free.root.path(), "handofffree01");
        let decision = helper_decision_path(free.root.path(), "handofffree01");
        let relaunched = free.root.path().join("relaunched.marker");
        let mut helper = spawn_script(
            &free,
            &runnable_answered(&marking_relaunch(&script, &relaunched), AppAnswer::ByTheApp),
        );
        let (outcome, status) = app_waits_for(&mut helper, free.root.path(), "handofffree01");
        assert_eq!(outcome, HelperAcceptance::Accepted);
        assert!(status.is_some(), "the helper ends by itself");
        assert!(relaunched.exists(), "the swap path relaunches");
        assert_eq!(read(&free, "AeroFTP.exe"), NEW_EXE);
        assert!(!has_staged_exe(&free.app, "AeroFTP.exe"));
        assert!(!ack.exists());
        assert!(!decision.exists());
    }

    /// A helper that holds the lock but cannot write its confirmation (here
    /// its folder is gone) did not lose the lock to another update: the app
    /// reports a helper that stopped, never another update, and the exit
    /// code is the failure's, not the held lock's.
    #[test]
    fn a_confirmation_that_cannot_be_written_is_not_reported_as_another_update() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let gone = fx.root.path().join("work-dir-gone");
        let (script, staged) = script_for_attempt_in(&fx, "ackfails01", &gone);
        drop(staged);
        let relaunched = fx.root.path().join("relaunched.marker");
        let mut helper = spawn_script(
            &fx,
            &runnable_answered(&marking_relaunch(&script, &relaunched), AppAnswer::ByTheApp),
        );
        let (outcome, status) = app_waits_for(&mut helper, &gone, "ackfails01");
        assert_eq!(outcome, HelperAcceptance::Stopped);
        assert_eq!(status.and_then(|s| s.code()), Some(1));
        assert!(!relaunched.exists());
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);
        assert!(!has_staged_exe(&fx.app, "AeroFTP.exe"));
        assert!(!fx.app.join(portable_docs::NEXT_DIR).exists());
    }

    /// A helper the app never answers (the app stopped waiting and reported
    /// the update as not applied) takes its confirmation back and stops: it
    /// never swaps, though nothing runs the app's exe any more, and it
    /// removes the attempt. An answer the app would give after that is not
    /// given, and neither is one to a helper that took its confirmation back.
    #[test]
    fn a_helper_without_the_app_s_answer_never_swaps() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let (script, staged) = script_for_attempt(&fx, "noanswer01");
        drop(staged);
        let ack = helper_ack_path(fx.root.path(), "noanswer01");
        let decision = helper_decision_path(fx.root.path(), "noanswer01");
        let relaunched = fx.root.path().join("relaunched.marker");
        let status = run(
            &fx,
            &runnable_answered(&marking_relaunch(&script, &relaunched), AppAnswer::Never),
        );
        assert!(!relaunched.exists(), "no relaunch without the app's answer");
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);
        assert!(!has_staged_exe(&fx.app, "AeroFTP.exe"));
        assert!(!fx.app.join(portable_docs::NEXT_DIR).exists());
        assert!(!fx.staged.stage_dir.exists());
        assert!(!fx.zip.exists());
        assert!(!ack.exists());
        assert!(!decision.exists());
        assert_eq!(status.code(), Some(1));
        // A late answer finds no confirmation: not given, nothing left.
        assert!(!answer_helper(&ack, &decision));
        assert!(!decision.exists());
        // A helper that took its confirmation back created the answer
        // folder itself: the app's creation fails, and so does the answer.
        std::fs::write(&ack, b"").expect("confirmation");
        std::fs::create_dir(&decision).expect("the helper's claim");
        assert!(!answer_helper(&ack, &decision));
        assert!(decision.is_dir(), "the helper's folder stays the helper's");
    }

    /// A folder at the name of a staged copy is not the update's: the helper
    /// never puts it in place of an installed exe and never deletes what is
    /// in it, while the staged copies that are files still go.
    #[test]
    fn a_folder_at_a_staged_copy_name_is_never_swapped_in_nor_emptied() {
        // The app's staged copy is a folder: no swap, no relaunch, the folder
        // and its file stay, and the CLI copies (files) go with the attempt.
        let fx = fixture();
        with_cli(&fx);
        let (script, staged) = script_for_attempt(&fx, "folderapp01");
        drop(staged);
        let app_copy = beside_path(&fx.current, "folderapp01");
        std::fs::remove_file(&app_copy).expect("staged app copy");
        std::fs::create_dir(&app_copy).expect("folder");
        std::fs::write(app_copy.join("sentinel.txt"), b"mine").expect("sentinel");
        let relaunched = fx.root.path().join("relaunched.marker");
        run(&fx, &runnable(&marking_relaunch(&script, &relaunched)));
        assert!(!relaunched.exists(), "no relaunch without the app swap");
        assert_eq!(read(&fx, "AeroFTP.exe"), OLD_EXE);
        assert_eq!(
            std::fs::read(app_copy.join("sentinel.txt")).expect("kept"),
            b"mine"
        );
        for (name, old, _) in CLI_FILES {
            assert!(
                !beside_path(&fx.app.join(name), "folderapp01").exists(),
                "{name}: a staged copy that is a file goes"
            );
            assert_eq!(read(&fx, name), old);
        }

        // A CLI exe's staged copy is a folder: the app and the other CLI exe
        // update, that one keeps the installed exe, its folder stays, and the
        // app log says so.
        let fx = fixture();
        with_cli(&fx);
        let (script, staged) = script_for_attempt(&fx, "foldercli01");
        drop(staged);
        let cli_copy = beside_path(&fx.app.join("aeroftp-cli.exe"), "foldercli01");
        std::fs::remove_file(&cli_copy).expect("staged cli copy");
        std::fs::create_dir(&cli_copy).expect("folder");
        std::fs::write(cli_copy.join("sentinel.txt"), b"mine").expect("sentinel");
        run(&fx, &runnable(&script));
        assert_eq!(read(&fx, "AeroFTP.exe"), NEW_EXE);
        assert_eq!(read(&fx, "aeroftp-cli.exe"), b"old cli");
        assert_eq!(read(&fx, "aeroftp-dispatch.exe"), b"new dispatch");
        assert_eq!(
            std::fs::read(cli_copy.join("sentinel.txt")).expect("kept"),
            b"mine"
        );
        let log = std::fs::read_to_string(&fx.log).expect("app log");
        assert!(
            log.contains("aeroftp-cli.exe update copy is not a file, kept the installed one"),
            "{log}"
        );
    }

    /// The folder check runs before every try, not once: a staged copy that
    /// becomes a folder while a try waits for the installed exe is never
    /// moved in place of it, for the app and for a CLI exe. The installed exe
    /// is read-only so the first `move /Y` fails; the line injected after
    /// that failure clears the attribute and, unless `as_folder` is false
    /// (the control: the second try then replaces it), turns the copy into a
    /// folder with a file in it.
    #[test]
    fn a_staged_copy_that_becomes_a_folder_between_tries_is_never_swapped_in() {
        for installed in ["AeroFTP.exe", "aeroftp-cli.exe"] {
            for as_folder in [true, false] {
                let fx = fixture();
                with_cli(&fx);
                let attempt = if as_folder {
                    "retryfolder01"
                } else {
                    "retryfile01"
                };
                let (script, staged) = script_for_attempt(&fx, attempt);
                drop(staged);
                let target = fx.app.join(installed);
                let copy = beside_path(&target, attempt);
                let mut readonly = std::fs::metadata(&target).expect("installed").permissions();
                readonly.set_readonly(true);
                std::fs::set_permissions(&target, readonly).expect("read-only");
                let change = if as_folder {
                    format!(
                        " & del /F /Q {copy} >nul 2>&1 & mkdir {copy} & (echo mine)>{sentinel}",
                        copy = quote_for_cmd(&copy),
                        sentinel = quote_for_cmd(&copy.join("sentinel.txt")),
                    )
                } else {
                    String::new()
                };
                let inject = format!(
                    "if \"%RETRY%\"==\"0\" (attrib -R {target} >nul 2>&1{change})\r\n",
                    target = quote_for_cmd(&target),
                );
                let this_move = format!("move /Y {} ", quote_for_cmd(&copy));
                let mut after_move = false;
                let mut injected = String::new();
                for line in script.split_inclusive('\n') {
                    if line.starts_with(&this_move) {
                        after_move = true;
                    } else if after_move && line.starts_with("set /a RETRY+=1") {
                        injected.push_str(&inject);
                        after_move = false;
                    }
                    injected.push_str(line);
                }
                assert!(
                    injected.contains(&inject),
                    "{installed}: no retry loop found"
                );
                run(&fx, &runnable(&injected));
                let new = if installed == "AeroFTP.exe" {
                    NEW_EXE.to_vec()
                } else {
                    b"new cli".to_vec()
                };
                if as_folder {
                    assert_ne!(read(&fx, installed), new, "{installed}");
                    assert!(
                        target.is_file(),
                        "{installed}: the installed exe stays a file"
                    );
                    assert!(
                        copy.join("sentinel.txt").is_file(),
                        "{installed}: the folder keeps its file"
                    );
                } else {
                    assert_eq!(
                        read(&fx, installed),
                        new,
                        "{installed}: the retry replaces it"
                    );
                    assert!(!copy.exists(), "{installed}");
                }
            }
        }
    }

    /// `script` with the relaunch (`start ...`) replaced by the creation of
    /// `marker`, so a test can see whether the helper reached it.
    fn marking_relaunch(script: &str, marker: &Path) -> String {
        script
            .split_inclusive('\n')
            .map(|line| {
                if line.trim_start().starts_with("start ") {
                    format!("type nul > {}\r\n", quote_for_cmd(marker))
                } else {
                    line.to_string()
                }
            })
            .collect()
    }

    #[test]
    fn published_batch_survives_the_handoff_gap_and_failed_later_attempt() {
        let mut fx_b = fixture();
        with_docs(&mut fx_b, |_| true);
        let attempt_b = "bbbb1111bbbb2222";
        let (script_b, mut staged_b) = script_for_attempt(&fx_b, attempt_b);
        let key_b = portable_docs::exe_key(&fx_b.staged.new_exe).expect("key B");
        staged_b.persist_handoff();
        drop(staged_b);

        let stage_c = fx_b.root.path().join("stage-c-handoff");
        std::fs::create_dir_all(&stage_c).expect("stage C");
        let exe_c = stage_c.join("AeroFTP.exe");
        let notices_c = stage_c.join("THIRD-PARTY-NOTICES.md");
        std::fs::write(&exe_c, b"exe C").expect("exe C");
        std::fs::write(&notices_c, b"notices C").expect("notices C");
        let staged_c = StagedPortable {
            new_exe: exe_c,
            new_marker: None,
            new_readme: None,
            new_license: None,
            new_notices: Some(notices_c),
            stage_dir: stage_c,
        };
        let attempt_c = "cccc3333cccc4444";
        let staged_c = stage_update_with(&staged_c, &fx_b.current, attempt_c, None)
            .expect("C stages in the handoff gap");
        assert_eq!(
            std::fs::read_to_string(
                fx_b.app
                    .join(portable_docs::PREV_DIR)
                    .join(portable_docs::KEY_FILE)
            )
            .expect("B set aside, not retired"),
            key_b
        );
        discard_staged(
            &fx_b.current,
            attempt_c,
            &staged_c.cli,
            staged_c.docs_key.as_deref(),
        );
        drop(staged_c);
        assert_eq!(
            std::fs::read_to_string(
                fx_b.app
                    .join(portable_docs::NEXT_DIR)
                    .join(portable_docs::KEY_FILE)
            )
            .expect("B restored"),
            key_b
        );

        run(&fx_b, &runnable(&script_b));
        assert_eq!(read(&fx_b, "AeroFTP.exe"), NEW_EXE);
        start_new_app(&fx_b);
        assert_eq!(read(&fx_b, "THIRD-PARTY-NOTICES.md"), b"new notices");
    }

    #[test]
    fn interrupted_sidecars_without_live_owner_do_not_block_a_later_update() {
        let mut fx = fixture();
        with_docs(&mut fx, |_| true);
        let mut staged_b =
            stage_update_with(&fx.staged, &fx.current, "bbbb1111bbbb2222", None).expect("stage B");
        let sidecar_b = beside_path(&fx.current, "bbbb1111bbbb2222");
        staged_b.interrupt_handoff();
        drop(staged_b);
        assert!(sidecar_b.is_file(), "interrupted B leaves its real sidecar");

        std::fs::write(&fx.staged.new_exe, b"exe C").expect("exe C");
        let mut staged_c = stage_update_with(&fx.staged, &fx.current, "cccc3333cccc4444", None)
            .expect("C reclaims dead B");
        let sidecar_c = beside_path(&fx.current, "cccc3333cccc4444");
        staged_c.interrupt_handoff();
        drop(staged_c);
        assert!(sidecar_c.is_file(), "interrupted C leaves its real sidecar");

        std::fs::write(&fx.staged.new_exe, b"exe D").expect("exe D");
        let key_d = portable_docs::exe_key(&fx.staged.new_exe).expect("key D");
        let staged_d = stage_update_with(&fx.staged, &fx.current, "dddd5555dddd6666", None)
            .expect("D must stage after interrupted B and C");
        assert_eq!(
            std::fs::read_to_string(
                fx.app
                    .join(portable_docs::NEXT_DIR)
                    .join(portable_docs::KEY_FILE)
            )
            .expect("D batch"),
            key_d
        );
        discard_staged(
            &fx.current,
            "dddd5555dddd6666",
            &staged_d.cli,
            staged_d.docs_key.as_deref(),
        );
    }

    /// Verifies the real `cmd.exe` handoff lock pattern used by
    /// `portable_helper_script`: while `:run_swap` holds handle 9 on the
    /// installation-scoped `.aeroftp-update.lock`, a concurrent
    /// `acquire_update_handoff_lock` fails; once `:run_swap` returns and the
    /// helper relaunches a long-lived child and exits, the lock is immediately
    /// free even while the relaunched child keeps running.
    #[test]
    fn helper_script_holds_handoff_lock_during_swap_and_releases_before_relaunch() {
        let root = tempfile::tempdir().expect("temp dir");
        let app = root.path().join("app");
        std::fs::create_dir_all(&app).expect("app");
        let lock_path = update_handoff_lock_path(&app);
        let paused = root.path().join("swap-paused.marker");
        let cont = root.path().join("swap-continue.marker");
        let script = root.path().join("handoff-test.cmd");
        let body = format!(
            "@echo off\r\n\
             setlocal enableextensions disabledelayedexpansion\r\n\
             call :run_swap 9>>{lock}\r\n\
             start \"\" /B cmd.exe /C \"ping 127.0.0.1 -n 4 >nul\"\r\n\
             exit /b 0\r\n\
             :run_swap\r\n\
             echo paused>{paused}\r\n\
             :wait_go\r\n\
             if exist {cont} exit /b 0\r\n\
             ping 127.0.0.1 -n 1 >nul\r\n\
             goto wait_go\r\n",
            lock = quote_for_cmd(&lock_path),
            paused = quote_for_cmd(&paused),
            cont = quote_for_cmd(&cont),
        );
        std::fs::write(&script, body).expect("write script");

        // Ended and reaped on any failed assertion: its wait has no bound.
        let mut child = HelperProcess(
            std::process::Command::new("cmd.exe")
                .args(["/D", "/C", "call"])
                .arg(&script)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn helper"),
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !paused.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "helper never reached paused state inside :run_swap"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // While `:run_swap` holds handle 9, a second attempt targeting the same
        // installation (independent of `%TEMP%`) must be rejected.
        let err = acquire_update_handoff_lock(&app)
            .expect_err("concurrent lock acquisition must fail during :run_swap");
        assert!(err.contains("already in progress"), "{err}");

        // Let `:run_swap` finish and the helper exit while the relaunched child runs.
        std::fs::write(&cont, b"go").expect("write continue");
        let status = child
            .finish(Duration::from_secs(30))
            .expect("the helper ends once released");
        assert!(status.success(), "helper exited with {status}");

        // Lock must now be acquirable immediately (not held by the relaunched child).
        let reacquired = acquire_update_handoff_lock(&app).expect(
            "handoff lock must be free after helper exits even while relaunched child runs",
        );
        drop(reacquired);
    }
}
