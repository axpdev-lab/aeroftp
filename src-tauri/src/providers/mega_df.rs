//! Shared MEGAcmd `mega-df` quota helper.
//!
//! `mega-df` is useful beyond quota parsing: when the MEGAcmd Server has
//! been stopped with `quit` or `exit`, invoking any `mega-*` command starts
//! it again in the background. Issue #253 relies on that warm-up behavior.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use tokio::process::Command;

use super::{FileVersion, ProviderError};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

const MEGA_DF_TIMEOUT_SECS: u64 = 30;
pub(crate) const MEGA_WEBDAV_TIMEOUT_SECS: u64 = 30;

/// Metadata key used to carry the GUI registry preset id through ProviderConfig.
pub const PROVIDER_ID_META_KEY: &str = "_aeroftp_provider_id";

#[cfg(test)]
thread_local! {
    /// The folder a test links the MEGAcmd stand-in into, for the commands
    /// this thread runs (a `#[tokio::test]` runs on one thread).
    static TEST_CMD_DIR: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Run this thread's MEGAcmd commands from `dir` (None: as installed).
/// Only the unix tests link the shell stand-in.
#[cfg(all(test, unix))]
pub(crate) fn use_test_commands(dir: Option<&std::path::Path>) {
    TEST_CMD_DIR.with(|cmd_dir| *cmd_dir.borrow_mut() = dir.map(std::path::Path::to_path_buf));
}

/// Resolve MEGAcmd executable path (checks PATH and common install locations).
pub(crate) fn resolve_mega_cmd(cmd: &str) -> String {
    #[cfg(test)]
    if let Some(dir) = TEST_CMD_DIR.with(|dir| dir.borrow().clone()) {
        return dir.join(cmd).to_string_lossy().into_owned();
    }
    #[cfg(windows)]
    {
        let program_files =
            std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".to_string());
        let local_appdata = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let candidates = [
            format!(r"{}\MEGAcmd\{}.bat", program_files, cmd),
            format!(r"{}\MEGAcmd\{}.exe", program_files, cmd),
            format!(r"{}\MEGAcmd\{}.bat", local_appdata, cmd),
            format!(r"{}\MEGAcmd\{}.exe", local_appdata, cmd),
        ];
        for candidate in &candidates {
            if std::path::Path::new(candidate).exists() {
                return candidate.clone();
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let candidates = [
            format!("/Applications/MEGAcmd.app/Contents/MacOS/{}", cmd),
            format!("/usr/local/bin/{}", cmd),
            format!("/opt/homebrew/bin/{}", cmd),
        ];
        for candidate in &candidates {
            if std::path::Path::new(candidate).exists() {
                return candidate.clone();
            }
        }
    }
    cmd.to_string()
}

/// True for WebDAV presets backed by the local MEGAcmd bridge.
pub(crate) fn is_megacmd_webdav_provider_id(provider_id: Option<&str>) -> bool {
    matches!(provider_id, Some("megacmd") | Some("megacmd-webdav"))
}

/// Query MEGAcmd account quota by spawning `mega-df`.
///
/// Returns `(used, total, versioning_bytes)`. `versioning_bytes` is the bytes
/// consumed by retained file versions ("Total size taken up by file versions"
/// in `mega-df` output), or `None` when the line is absent. A command that
/// does not start is an error: `NotSupported` is remembered as "this account
/// has no quota" and replaces the figure saved on the profile.
pub async fn mega_df_query() -> Result<(u64, u64, Option<u64>), ProviderError> {
    let resolved_cmd = resolve_mega_cmd("mega-df");
    let mut cmd = Command::new(&resolved_cmd);
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(MEGA_DF_TIMEOUT_SECS),
        cmd.output(),
    )
    .await
    .map_err(|_| ProviderError::Timeout)?
    .map_err(|e| {
        ProviderError::ServerError(format!(
            "mega-df is not available (resolved: {}): {}",
            resolved_cmd, e
        ))
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            stdout.trim().to_string()
        } else {
            stderr
        };
        let detail = served_origins_only(&detail);
        if megacmd_not_logged_in(output.status.code(), &detail) {
            return Err(ProviderError::AuthenticationFailed(format!(
                "mega-df: {}",
                detail
            )));
        }
        return Err(ProviderError::ServerError(format!("mega-df: {}", detail)));
    }

    parse_mega_df_output(&stdout)
}

/// Spawn a MEGAcmd command and capture its output with a timeout.
async fn run_mega_cmd_capture(
    cmd: &str,
    args: &[&str],
) -> Result<std::process::Output, ProviderError> {
    run_mega_cmd_capture_within(cmd, args, MEGA_WEBDAV_TIMEOUT_SECS).await
}

/// [`run_mega_cmd_capture`] with its own deadline in seconds.
async fn run_mega_cmd_capture_within(
    cmd: &str,
    args: &[&str],
    secs: u64,
) -> Result<std::process::Output, ProviderError> {
    run_mega_cmd_capture_at(&resolve_mega_cmd(cmd), cmd, args, secs).await
}

/// [`run_mega_cmd_capture_within`] with the executable already resolved
/// (`resolved_cmd`).
async fn run_mega_cmd_capture_at(
    resolved_cmd: &str,
    cmd: &str,
    args: &[&str],
    secs: u64,
) -> Result<std::process::Output, ProviderError> {
    let mut command = Command::new(resolved_cmd);
    command.args(args);
    // #360: tear the child down if its future is dropped (connect cancelled) or
    // the timeout fires, instead of orphaning a blocked `mega-webdav /` process.
    command.kill_on_drop(true);
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    tokio::time::timeout(std::time::Duration::from_secs(secs), command.output())
        .await
        .map_err(|_| ProviderError::Timeout)?
        .map_err(|e| {
            ProviderError::NotSupported(format!(
                "{} is not available (resolved: {}): {}",
                cmd, resolved_cmd, e
            ))
        })
}

/// How long a version transfer may say nothing before it counts as stalled:
/// the native provider's transfer idle limit. A transfer that still writes
/// its progress lines is never cut, however slow; a deadline on the whole
/// command cut a version arriving below 256 KiB/s.
fn transfer_idle_secs() -> u64 {
    #[cfg(test)]
    if let Some(secs) = TEST_IDLE_SECS.with(|secs| secs.get()) {
        return secs;
    }
    super::mega::MEGA_TRANSFER_IDLE_SECS
}

#[cfg(test)]
thread_local! {
    /// The transfer idle limit a test sets on its thread.
    static TEST_IDLE_SECS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Run a MEGAcmd transfer (`cmd` with `args`), cut only after
/// [`transfer_idle_secs`] with nothing on either stream.
async fn run_mega_transfer(
    cmd: &str,
    args: &[&str],
) -> Result<std::process::Output, ProviderError> {
    let resolved = resolve_mega_cmd(cmd);
    let mut command = Command::new(&resolved);
    command.args(args);
    command.kill_on_drop(true);
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    super::mega::MegaCmdProvider::run_transfer_once(command, transfer_idle_secs(), &|_| {})
        .await
        .map_err(|failure| match failure {
            None => ProviderError::Timeout,
            Some(e) => ProviderError::NotSupported(format!(
                "{cmd} is not available (resolved: {resolved}): {e}"
            )),
        })
}

/// The account MEGAcmd is logged in to now, as `mega-whoami` prints it.
pub async fn megacmd_account() -> Result<String, ProviderError> {
    let output = run_mega_cmd_capture("mega-whoami", &[]).await?;
    if !output.status.success() {
        return Err(mega_cmd_failure("mega-whoami", &output));
    }
    let account = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if account.is_empty() {
        return Err(ProviderError::ServerError(
            "mega-whoami named no account".to_string(),
        ));
    }
    Ok(account)
}

/// Refuse unless MEGAcmd is still logged in to `connected`, the account
/// read when this session connected: the MEGAcmd daemon is shared, and a
/// login to another account in the meantime would answer the versions of
/// that account's file of the same path. The refusal names no account.
pub async fn require_megacmd_account(connected: Option<&str>) -> Result<(), ProviderError> {
    let Some(connected) = connected else {
        return Err(ProviderError::NotSupported(
            "MEGAcmd did not say which account it was logged in to when this connection \
             opened: reconnect to read versions"
                .to_string(),
        ));
    };
    if megacmd_account().await? != connected {
        return Err(ProviderError::AuthenticationFailed(
            "MEGAcmd is now logged in to another account than the one this connection opened \
             with: reconnect before reading versions"
                .to_string(),
        ));
    }
    Ok(())
}

/// MEGA-absolute path for a remote path arriving from the WebDAV bridge (which
/// serves the account root) or the native MEGAcmd provider.
fn mega_abs_path(remote_path: &str) -> String {
    if remote_path.starts_with('/') {
        remote_path.to_string()
    } else {
        format!("/{}", remote_path)
    }
}

/// MEGAcmd's exit status for "needs logging in" (MCMD_NOTLOGGEDIN = -57 in
/// src/megacmdcommonutils.h, returned positive by the client on every
/// platform).
const MCMD_NOTLOGGEDIN_EXIT: i32 = 57;

/// Whether a failed MEGAcmd command says the session is gone: its exit
/// status decides; the wording is read only when the status says nothing
/// (an older client, a status of 1). #1506 row 164.
fn megacmd_not_logged_in(code: Option<i32>, detail: &str) -> bool {
    if code == Some(MCMD_NOTLOGGEDIN_EXIT) {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("not logged in")
        || lower.contains("not logged-in")
        || lower.contains("login required")
}

/// Map a non-success MEGAcmd exit to a typed error: "not logged in" becomes an
/// auth error (mirrors `mega_df_query`), everything else a server error.
fn mega_cmd_failure(label: &str, output: &std::process::Output) -> ProviderError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if stderr.is_empty() { stdout } else { stderr };
    if megacmd_not_logged_in(output.status.code(), &detail) {
        ProviderError::AuthenticationFailed(format!("{}: {}", label, detail))
    } else {
        ProviderError::ServerError(format!("{}: {}", label, detail))
    }
}

/// The version chain of the MEGA file at `path`, current first, as the
/// native MEGAcmd provider lists it: each id is the version's handle
/// (`H:...`), which names that one node. The `<path>#<time>` address the
/// bridge used before names the first version of a second, and two versions
/// written in one second share it (measured 2026-11-18): the older one could
/// not be fetched.
async fn mega_version_rows(path: &str) -> Result<Vec<FileVersion>, ProviderError> {
    let output =
        run_mega_cmd_capture("mega-ls", &["-l", "--versions", "--show-handles", path]).await?;
    if !output.status.success() {
        return Err(mega_cmd_failure("mega-ls --versions", &output));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    super::mega::mega_versions_current_first(super::mega::parse_mega_ls_version_handles(
        &stdout, path,
    )?)
}

/// List the retained versions of a MEGA file (`mega-ls -l --versions
/// --show-handles`).
pub async fn mega_list_versions(remote_path: &str) -> Result<Vec<FileVersion>, ProviderError> {
    mega_version_rows(&mega_abs_path(remote_path)).await
}

/// The listed size of `version_id` among `listed`, the versions of `path`:
/// a handle names any node, so one that is not in the file's chain is
/// refused, as is an id that is not a handle.
fn listed_version_size(
    listed: &[FileVersion],
    path: &str,
    version_id: &str,
) -> Result<u64, ProviderError> {
    if !super::mega::is_mega_handle(version_id) {
        return Err(ProviderError::InvalidPath(format!(
            "'{version_id}' is not a MEGA version id: list its versions again"
        )));
    }
    listed
        .iter()
        .find(|v| v.id == version_id)
        .map(|v| v.size)
        .ok_or_else(|| ProviderError::NotFound(format!("{path} has no version {version_id}")))
}

/// Fetch one version of `path` (`mega-get H:<handle>`) to a fresh temp file
/// (removed when the guard goes), taken only whole: a regular file at the
/// size `listed` (its version rows) gives it.
async fn mega_fetch_version_to_temp(
    path: &str,
    version_id: &str,
    listed: &[FileVersion],
) -> Result<super::VersionTempFile, ProviderError> {
    let size = listed_version_size(listed, path, version_id)?;
    let temp = super::VersionTempFile::new("aeroftp_megaver").map_err(ProviderError::IoError)?;
    let temp_str = temp.0.to_string_lossy().to_string();
    // Cut on silence only: a slow version still arriving is not a stall.
    let output = run_mega_transfer("mega-get", &[version_id, &temp_str]).await?;
    if !output.status.success() {
        return Err(mega_cmd_failure("mega-get version", &output));
    }
    let written = std::fs::symlink_metadata(&temp.0)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| m.len());
    if written != Some(size) {
        return Err(ProviderError::TransferFailed(format!(
            "MEGA sent {} of the {size} bytes of version {version_id} of {path}: nothing was \
             changed, try again",
            written.unwrap_or(0)
        )));
    }
    Ok(temp)
}

/// Download a specific MEGA version to `local_path`, written as every
/// download writes ([`super::copy_version_into_place`] where a rename across
/// file systems is not possible).
pub async fn mega_download_version(
    remote_path: &str,
    version_id: &str,
    local_path: &str,
) -> Result<(), ProviderError> {
    let path = mega_abs_path(remote_path);
    let listed = mega_version_rows(&path).await?;
    let temp = mega_fetch_version_to_temp(&path, version_id, &listed).await?;
    if tokio::fs::rename(&temp.0, local_path).await.is_err() {
        super::copy_version_into_place(&temp.0, local_path).await?;
    }
    Ok(())
}

/// Interpret a `mega-webdav /` invocation. Pure, for testability.
///
/// `mega-webdav /` is idempotent: re-running it when the bridge is already up is
/// a no-op the user would do themselves. We treat a clean exit, or output that
/// says the location is already served, as success; "not logged in" becomes an
/// actionable auth error; anything else surfaces verbatim.
pub(crate) fn classify_mega_webdav_result(
    success: bool,
    code: Option<i32>,
    combined: &str,
) -> Result<(), ProviderError> {
    if success {
        return Ok(());
    }
    let lower = combined.to_ascii_lowercase();
    // No exit status is documented for "already served": the phrase is
    // kept, and it counts only with the served URL parsed from the output.
    if lower.contains("already being served at") && parse_mega_webdav_url(combined).is_some() {
        return Ok(());
    }
    if megacmd_not_logged_in(code, combined) {
        return Err(ProviderError::AuthenticationFailed(
            "MEGAcmd has no active session; run `mega-login <email>` once in the MEGAcmd \
             terminal, then reconnect (the anonymous local-WebDAV bridge carries no MEGA \
             credentials, so AeroFTP cannot log in for you)"
                .to_string(),
        ));
    }
    Err(ProviderError::ServerError(format!(
        "mega-webdav /: {}",
        served_origins_only(combined.trim())
    )))
}

/// `output` with each address cut to its origin. MEGAcmd serves the account
/// under `/<handle>/Cloud%20Drive`, and that handle is what lets any local
/// process reach the drive with no password, so it stays out of an error.
fn served_origins_only(output: &str) -> String {
    static ADDRESS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)https?://[^\s'\x22<>]+").unwrap());
    ADDRESS
        .replace_all(output, |found: &regex::Captures| {
            crate::local_bridge::url_origin(&found[0])
        })
        .into_owned()
}

/// Ensure the local MEGAcmd WebDAV bridge is serving the account root.
///
/// Zero-config bridge (issue #275 17076174): a MEGAcmd Server restart drops the
/// `webdav` location, forcing the user back to the terminal to re-run
/// `webdav /`. Driving it here removes that recurring step. It requires an
/// existing `mega-login` session: the bridge preset is anonymous and carries no
/// MEGA credentials, so the one-time login stays manual until a credentialled
/// MEGAcmd connection mode exists. Best-effort: callers treat any error as
/// non-fatal and fall back to the existing connection probe.
///
/// Returns the URL the bridge serves the account at, when the output names
/// one: MEGAcmd 2.6 serves it under `/<handle>/Cloud%20Drive`, not at the
/// server root, see [`megacmd_served_base`].
pub async fn ensure_megacmd_webdav_bridge() -> Result<Option<String>, ProviderError> {
    let output = run_mega_cmd_capture("mega-webdav", &["/"]).await?;
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    classify_mega_webdav_result(output.status.success(), output.status.code(), &combined)?;
    Ok(parse_mega_webdav_url(&combined))
}

/// The base a MEGAcmd WebDAV profile should connect to, when it is not the
/// one saved. MEGAcmd 2.6 serves the account under `/<handle>/Cloud%20Drive`
/// (`mega-webdav /` prints `Serving via webdav /: http://127.0.0.1:4443/<handle>/Cloud%20Drive`),
/// and a profile aimed at the server root could list but not create a folder:
/// `MKCOL` answered 404 there. `Some(served)` only when the profile points at
/// that server's root (same scheme, host and port, empty path) and the bridge
/// serves a path below it. A profile that names a path of its own, another
/// host or port, or an older MEGAcmd that serves the root, keeps its URL.
/// Pure, for testing; the saved profile is never rewritten.
pub(crate) fn megacmd_served_base(profile_url: &str, served_url: &str) -> Option<String> {
    let profile = reqwest::Url::parse(profile_url.trim()).ok()?;
    let served = reqwest::Url::parse(served_url.trim()).ok()?;
    let same_server = profile.scheme() == served.scheme()
        && profile.host_str() == served.host_str()
        && profile.port_or_known_default() == served.port_or_known_default();
    let profile_at_root = profile.path().trim_matches('/').is_empty();
    let served_below_root = !served.path().trim_matches('/').is_empty();
    (same_server && profile_at_root && served_below_root)
        .then(|| served_url.trim().trim_end_matches('/').to_string())
}

/// The URL a MEGAcmd WebDAV session connects to, chosen on every connect from
/// the profile's own URL, the one the session used so far, and the URL the
/// bridge reports serving now (`None` when `mega-webdav /` printed none).
/// Pure, for testing.
pub(crate) fn megacmd_session_url(
    profile_url: &str,
    current_url: &str,
    served: Option<&str>,
) -> String {
    match served {
        // Always from the profile's URL: after a first move the session's own
        // URL is a served path, which would make every later move look like a
        // profile with a path of its own.
        Some(served) => {
            megacmd_served_base(profile_url, served).unwrap_or_else(|| profile_url.to_string())
        }
        None => current_url.to_string(),
    }
}

/// Extract the served WebDAV URL from `mega-webdav /` output. Pure, for testing.
///
/// MEGAcmd prints the address whether the location is freshly served
/// ("Serving via webdav: http://127.0.0.1:4443/") or already up
/// ("/: already being served at http://127.0.0.1:4443/"). We take the first
/// http(s) token and trim any trailing prose punctuation.
pub(crate) fn parse_mega_webdav_url(combined: &str) -> Option<String> {
    let lower = combined.to_ascii_lowercase();
    let start = match (lower.find("http://"), lower.find("https://")) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let rest = &combined[start..];
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let mut url = rest[..end].to_string();
    while url.ends_with(['.', ',', ';', ')', ']', '"', '\'']) {
        url.pop();
    }
    // Reject a bare scheme with no host.
    if url.starts_with("http://") && url.len() > "http://".len()
        || url.starts_with("https://") && url.len() > "https://".len()
    {
        Some(url)
    } else {
        None
    }
}

/// Resolve the local MEGAcmd WebDAV bridge URL by running `mega-webdav /`.
///
/// Mirrors `mega_df_query`: the same idempotent invocation that ensures the
/// bridge is up also prints its address, so AeroFTP can fill the Endpoint URL
/// field instead of asking the user to copy it from the MEGAcmd terminal
/// (#215). Auth/server failures surface as the actionable errors from
/// `classify_mega_webdav_result`; a clean run with no parseable URL is a
/// parse error.
pub async fn mega_webdav_url_query() -> Result<String, ProviderError> {
    let output = run_mega_cmd_capture("mega-webdav", &["/"]).await?;
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    classify_mega_webdav_result(output.status.success(), output.status.code(), &combined)?;
    parse_mega_webdav_url(&combined).ok_or_else(|| {
        ProviderError::ParseError(format!(
            "Could not parse the WebDAV URL from mega-webdav / output: {}",
            served_origins_only(combined.trim())
        ))
    })
}

pub(crate) fn parse_mega_df_output(output: &str) -> Result<(u64, u64, Option<u64>), ProviderError> {
    let mut used = None;
    let mut total = None;
    let mut versioning = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        let (label, rest) = line
            .split_once(':')
            .map(|(label, rest)| (label.trim().to_ascii_lowercase(), rest.trim()))
            .unwrap_or_else(|| (line.to_ascii_lowercase(), line));

        let numbers = integer_tokens(rest);
        if numbers.is_empty() {
            continue;
        }

        // "Total size taken up by file versions: N" reports the bytes held by
        // retained versions. It contains "total" but is neither the used nor
        // the capacity row, so match it first and skip the used/total checks.
        if label.contains("file versions") || label.contains("file version") {
            versioning = Some(number_before_bytes(rest).unwrap_or(numbers[0]));
            continue;
        }

        let is_used_label = label.contains("used storage")
            || label.contains("storage used")
            || (label.contains("used") && !label.contains("total"));
        let is_total_label = label.contains("total storage")
            || label.contains("storage total")
            || label.contains("capacity");

        let rest_lower = rest.to_ascii_lowercase();
        if rest_lower.contains(" of ")
            && numbers.len() >= 2
            && (is_used_label || is_total_label || label == "total")
        {
            used = Some(numbers[0]);
            if let Some((_, after_of)) = rest_lower.split_once(" of ") {
                if let Some(total_value) = integer_tokens(after_of).first().copied() {
                    total = Some(total_value);
                }
            }
            continue;
        }

        let byte_value = number_before_bytes(rest).unwrap_or(numbers[0]);

        if is_used_label {
            used = Some(byte_value);
        }
        if is_total_label {
            total = Some(byte_value);
        }
    }

    let used = used.ok_or_else(|| {
        ProviderError::ParseError(format!(
            "Could not parse USED STORAGE from mega-df output: {}",
            output.trim()
        ))
    })?;
    let total = total.ok_or_else(|| {
        ProviderError::ParseError(format!(
            "Could not parse TOTAL STORAGE from mega-df output: {}",
            output.trim()
        ))
    })?;

    Ok((used, total, versioning))
}

fn number_before_bytes(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let bytes_pos = lower.find("bytes")?;
    integer_tokens(&text[..bytes_pos]).pop()
}

fn integer_tokens(text: &str) -> Vec<u64> {
    let mut out = Vec::new();
    let mut current = String::new();

    for ch in text.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if (ch == ',' || ch == '_') && !current.is_empty() {
            continue;
        } else if !current.is_empty() {
            if let Ok(value) = current.parse::<u64>() {
                out.push(value);
            }
            current.clear();
        }
    }

    if !current.is_empty() {
        if let Ok(value) = current.parse::<u64>() {
            out.push(value);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Link `scripts` (name, body) into `dir` as this thread's MEGAcmd.
    #[cfg(unix)]
    fn link_scripts(dir: &std::path::Path, scripts: &[(&str, &str)]) {
        use std::os::unix::fs::PermissionsExt;
        for (name, body) in scripts {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        use_test_commands(Some(dir));
    }

    /// Without the command the quota is unknown, not absent.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_mega_df_is_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        use_test_commands(Some(dir.path()));
        let read = mega_df_query().await;
        use_test_commands(None);
        assert!(
            matches!(&read, Err(ProviderError::ServerError(m)) if m.contains("mega-df is not available")),
            "{read:?}"
        );
    }

    /// A version still sending its progress lines is not cut, however long
    /// it takes; one that says nothing for the idle limit is, and the
    /// destination keeps its bytes.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_version_is_not_cut_and_a_silent_one_is() {
        let dir = tempfile::tempdir().unwrap();
        link_scripts(
            dir.path(),
            &[
                (
                    "mega-ls",
                    "#!/bin/sh
echo 'FLAGS VERS      SIZE            DATE          HANDLE NAME'
echo '----    2            6 16Nov2026 15:53:00 H:sAAAAAA2 s.txt'
echo ''
echo 'Versions of s.txt:'
echo '----    2            6 16Nov2026 15:53:00 H:sAAAAAA2 s.txt#1794840780'
echo '----    1            6 16Nov2026 15:52:57 H:sAAAAAA1 s.txt#1794840777'
",
                ),
                (
                    "mega-get",
                    "#!/bin/sh
here=$(dirname \"$0\")
if [ -f \"$here/silent\" ]; then sleep 3; exit 0; fi
for p in 20 40 60 80; do
    printf 'TRANSFERRING ||####..........||(%s/100 MB: %s.00 %%) \\000\\r' \"$p\" \"$p\" >&2
    sleep 0.6
done
printf 'sixsix' > \"$2\"
printf '\\nDownload finished: %s\\n' \"$2\"
",
                ),
            ],
        );
        TEST_IDLE_SECS.with(|secs| secs.set(Some(1)));
        let slow = dir.path().join("slow.txt");
        std::fs::write(&slow, "mine").unwrap();
        let fetched = mega_download_version("/s.txt", "H:sAAAAAA1", slow.to_str().unwrap()).await;
        std::fs::write(dir.path().join("silent"), "").unwrap();
        let silent = dir.path().join("silent.txt");
        std::fs::write(&silent, "mine").unwrap();
        let stalled = mega_download_version("/s.txt", "H:sAAAAAA1", silent.to_str().unwrap()).await;
        TEST_IDLE_SECS.with(|secs| secs.set(None));
        use_test_commands(None);
        fetched.expect("a slow version that kept reporting progress");
        assert_eq!(std::fs::read_to_string(&slow).unwrap(), "sixsix");
        assert!(
            matches!(stalled, Err(ProviderError::Timeout)),
            "{stalled:?}"
        );
        assert_eq!(std::fs::read_to_string(&silent).unwrap(), "mine");
    }

    #[test]
    fn parses_used_and_total_storage_rows() {
        let output = "\
USED STORAGE: 5368709120 bytes (5.0 GB)
TOTAL STORAGE: 21474836480 bytes (20.0 GB)
";
        assert_eq!(
            parse_mega_df_output(output).unwrap(),
            (5_368_709_120, 21_474_836_480, None)
        );
    }

    #[test]
    fn parses_total_of_format() {
        let output = "Total: 5368709120 of 21474836480 bytes used";
        assert_eq!(
            parse_mega_df_output(output).unwrap(),
            (5_368_709_120, 21_474_836_480, None)
        );
    }

    #[test]
    fn parses_megacmd_stdout_with_total_on_used_storage_row() {
        let output = "\
Cloud drive:             313221381 in      17 file(s) and       6 folder(s)
Inbox:                           0 in       0 file(s) and       0 folder(s)
Rubbish bin:             535035904 in       3 file(s) and       3 folder(s)
---------------------------------------------------------------------------
USED STORAGE:            848257285                   0.03% of 3303903592448
---------------------------------------------------------------------------
Total size taken up by file versions:     31457280
";
        assert_eq!(
            parse_mega_df_output(output).unwrap(),
            (848_257_285, 3_303_903_592_448, Some(31_457_280))
        );
    }

    #[test]
    fn versioning_bytes_is_none_when_line_absent() {
        let output = "\
USED STORAGE: 5368709120 bytes (5.0 GB)
TOTAL STORAGE: 21474836480 bytes (20.0 GB)
";
        assert_eq!(parse_mega_df_output(output).unwrap().2, None);
    }

    #[test]
    fn parses_versioning_bytes_with_bytes_suffix() {
        let output = "\
USED STORAGE:            848257285                   0.03% of 3303903592448
Total size taken up by file versions:     31457280 bytes (30.0 MB)
";
        assert_eq!(
            parse_mega_df_output(output).unwrap(),
            (848_257_285, 3_303_903_592_448, Some(31_457_280))
        );
    }

    #[test]
    fn missing_total_is_parse_error() {
        let err = parse_mega_df_output("USED STORAGE: 5368709120 bytes").unwrap_err();
        assert!(matches!(err, ProviderError::ParseError(_)));
        assert!(err.to_string().contains("TOTAL STORAGE"));
    }

    #[test]
    fn missing_used_is_parse_error() {
        let err = parse_mega_df_output("TOTAL STORAGE: 21474836480 bytes").unwrap_err();
        assert!(matches!(err, ProviderError::ParseError(_)));
        assert!(err.to_string().contains("USED STORAGE"));
    }

    #[test]
    fn empty_output_is_parse_error() {
        let err = parse_mega_df_output("").unwrap_err();
        assert!(matches!(err, ProviderError::ParseError(_)));
    }

    #[test]
    fn resolves_plain_name_when_binary_is_not_in_known_locations() {
        let out = resolve_mega_cmd("mega-df");
        assert!(!out.is_empty());
        assert!(out.contains("mega-df") || out.ends_with("mega-df"));
    }

    #[test]
    fn mega_webdav_clean_exit_is_ok() {
        assert!(classify_mega_webdav_result(true, None, "").is_ok());
    }

    #[test]
    fn mega_webdav_already_served_is_ok() {
        assert!(classify_mega_webdav_result(
            false,
            None,
            "/: already being served at http://127.0.0.1:4443/"
        )
        .is_ok());
    }

    #[test]
    fn mega_webdav_failure_with_incidental_already_is_not_success() {
        let result = classify_mega_webdav_result(
            false,
            None,
            "Failed to initialize WebDAV: port 4443 is already allocated",
        );
        assert!(
            matches!(result, Err(ProviderError::ServerError(_))),
            "one incidental word must not erase one failed command"
        );
    }

    #[test]
    fn mega_webdav_not_logged_in_is_auth_error() {
        let err = classify_mega_webdav_result(false, None, "[err: Not logged in.]").unwrap_err();
        assert!(matches!(err, ProviderError::AuthenticationFailed(_)));
        assert!(err.to_string().to_lowercase().contains("mega-login"));
    }

    #[test]
    fn mega_webdav_unknown_failure_is_server_error() {
        // The exit status decides whatever the words: 57 is MCMD_NOTLOGGEDIN.
        assert!(matches!(
            classify_mega_webdav_result(false, Some(57), "Sitzung abgelaufen"),
            Err(ProviderError::AuthenticationFailed(_))
        ));
        assert!(megacmd_not_logged_in(Some(57), "Sessione scaduta"));
        assert!(!megacmd_not_logged_in(Some(53), "Couldn't find /x"));
        let err = classify_mega_webdav_result(false, None, "some other failure").unwrap_err();
        assert!(matches!(err, ProviderError::ServerError(_)));
    }

    /// A failed `mega-webdav /` can print the address it serves; the error
    /// keeps its origin and drops the handle path, which opens the drive.
    #[test]
    fn a_mega_webdav_failure_names_the_origin_and_not_the_handle() {
        let err = classify_mega_webdav_result(
            false,
            Some(1),
            "[err: failed to serve http://127.0.0.1:4443/H4ndl3Tok/Cloud%20Drive: port busy]",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("http://127.0.0.1:4443 "), "{err}");
        assert!(!err.contains("H4ndl3Tok"), "{err}");
        assert!(!err.contains("Cloud%20Drive"), "{err}");
        // A scheme is case-insensitive, and an echoed name can carry any case.
        let err = classify_mega_webdav_result(
            false,
            Some(1),
            "[err: failed HTTPS://127.0.0.1:4443/H4ndl3Tok/Cloud%20Drive]",
        )
        .unwrap_err()
        .to_string();
        assert!(!err.contains("H4ndl3Tok"), "{err}");
    }

    #[test]
    fn parses_webdav_url_from_already_served() {
        assert_eq!(
            parse_mega_webdav_url("/: already being served at http://127.0.0.1:4443/"),
            Some("http://127.0.0.1:4443/".to_string())
        );
    }

    #[test]
    fn parses_webdav_url_from_fresh_serve() {
        assert_eq!(
            parse_mega_webdav_url("Serving via webdav: http://127.0.0.1:4443/."),
            Some("http://127.0.0.1:4443/".to_string())
        );
    }

    #[test]
    fn parses_https_webdav_url_when_tls_enabled() {
        assert_eq!(
            parse_mega_webdav_url("served at https://127.0.0.1:4443/ (TLS)"),
            Some("https://127.0.0.1:4443/".to_string())
        );
    }

    #[test]
    fn parses_the_served_path_in_every_megacmd_26_form() {
        let served = "http://127.0.0.1:4443/aBcD1234/Cloud%20Drive";
        for output in [
            "Serving via webdav /: http://127.0.0.1:4443/aBcD1234/Cloud%20Drive",
            "/: already being served at http://127.0.0.1:4443/aBcD1234/Cloud%20Drive",
            "WEBDAV SERVED LOCATIONS:\n/: http://127.0.0.1:4443/aBcD1234/Cloud%20Drive\n",
        ] {
            assert_eq!(
                parse_mega_webdav_url(output).as_deref(),
                Some(served),
                "{output}"
            );
        }
    }

    #[test]
    fn a_root_profile_moves_to_the_served_path_and_nothing_else_does() {
        let served = "http://127.0.0.1:4443/aBcD1234/Cloud%20Drive";
        // The profile the GUI preset saves, with and without a trailing slash.
        for profile in ["http://127.0.0.1:4443/", "http://127.0.0.1:4443"] {
            assert_eq!(
                megacmd_served_base(profile, served).as_deref(),
                Some(served),
                "{profile}"
            );
        }
        // A trailing slash on the served URL is not carried over.
        assert_eq!(
            megacmd_served_base("http://127.0.0.1:4443/", &format!("{served}/")).as_deref(),
            Some(served)
        );
        // A profile that already names a path keeps it.
        assert_eq!(megacmd_served_base(served, served), None);
        assert_eq!(
            megacmd_served_base("http://127.0.0.1:4443/Other", served),
            None
        );
        // Another host, port or scheme is another server.
        assert_eq!(megacmd_served_base("http://localhost:4443/", served), None);
        assert_eq!(megacmd_served_base("http://127.0.0.1:4444/", served), None);
        assert_eq!(megacmd_served_base("https://127.0.0.1:4443/", served), None);
        // An older MEGAcmd that serves the root: nothing to move.
        assert_eq!(
            megacmd_served_base("http://127.0.0.1:4443/", "http://127.0.0.1:4443/"),
            None
        );
        assert_eq!(megacmd_served_base("not a url", served), None);
    }

    #[test]
    fn a_reconnect_follows_the_path_the_bridge_serves_now() {
        let root = "http://127.0.0.1:4443/";
        let first = "http://127.0.0.1:4443/aBcD1234/Cloud%20Drive";
        let second = "http://127.0.0.1:4443/eFgH5678/Cloud%20Drive";
        // First connect of a profile saved at the root.
        assert_eq!(megacmd_session_url(root, root, Some(first)), first);
        // A reconnect of the same session after the bridge moved (another
        // account logged in to MEGAcmd): the new path, not the old one.
        assert_eq!(megacmd_session_url(root, first, Some(second)), second);
        // A bridge that serves the root again: back to the profile's URL.
        assert_eq!(megacmd_session_url(root, first, Some(root)), root);
        // Nothing learned from the bridge: the session keeps its URL.
        assert_eq!(megacmd_session_url(root, first, None), first);
        // A profile with a path of its own is never moved.
        assert_eq!(megacmd_session_url(first, first, Some(second)), first);
    }

    #[test]
    fn webdav_url_absent_returns_none() {
        assert_eq!(parse_mega_webdav_url("[err: Not logged in.]"), None);
    }

    /// The bridge takes the chain as the native provider does: by handle.
    /// Three versions written in one second (measured 2026-11-18, all
    /// `#1795020505`) keep three ids, each fetched as itself; a handle that
    /// is not in the file's chain, or an epoch id, is refused.
    #[test]
    fn versions_of_one_second_keep_distinct_ids_on_the_bridge() {
        let output = "\
FLAGS VERS      SIZE            DATE          HANDLE NAME
----    3           16 18Nov2026 17:48:25 H:7uoGxRAR d1/a.txt

Versions of d1/a.txt:
----    3           16 18Nov2026 17:48:25 H:7uoGxRAR a.txt#1795020505
----    2           17 18Nov2026 17:48:25 H:zq4y3ZYY a.txt#1795020505
----    1           18 18Nov2026 17:48:25 H:GmoGXB5Q a.txt#1795020505
";
        let listed = super::super::mega::mega_versions_current_first(
            super::super::mega::parse_mega_ls_version_handles(output, "/d1/a.txt").unwrap(),
        )
        .unwrap();
        let ids: Vec<&str> = listed.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["H:7uoGxRAR", "H:zq4y3ZYY", "H:GmoGXB5Q"]);
        assert_eq!(
            listed_version_size(&listed, "/d1/a.txt", "H:zq4y3ZYY").unwrap(),
            17
        );
        assert_eq!(
            listed_version_size(&listed, "/d1/a.txt", "H:GmoGXB5Q").unwrap(),
            18
        );
        assert!(listed_version_size(&listed, "/d1/a.txt", "H:other111").is_err());
        assert!(listed_version_size(&listed, "/d1/a.txt", "1795020505").is_err());
        // A folder's listing: no child's chain passes for the folder's.
        let folder = "\
Versions of d1/a.txt:
----    2           17 18Nov2026 17:48:25 H:zq4y3ZYY a.txt#1795020505
";
        assert!(super::super::mega::parse_mega_ls_version_handles(folder, "/d1").is_err());
    }
}
