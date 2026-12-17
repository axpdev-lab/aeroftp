// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Git-specialized coding-agent operations.

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::ai_core::local_tools::{is_dangerous_root, validate_path_native};

const MAX_GIT_PATHS: usize = 100;
const DEFAULT_DIFF_BYTES: usize = 64 * 1024;
const MAX_DIFF_BYTES: usize = 256 * 1024;
const DEFAULT_LOG_COUNT: usize = 20;
const MAX_LOG_COUNT: usize = 200;
const MAX_GIT_REF_LEN: usize = 200;
const LOG_FORMAT: &str = "%H%x1f%h%x1f%an%x1f%aI%x1f%s";

#[cfg(windows)]
pub(crate) const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
pub(crate) const NULL_DEVICE: &str = "/dev/null";

/// Inherited git environment variables that could redirect repository discovery
/// or inject external commands/config. Cleared on every isolated git call.
pub(crate) const STRIPPED_GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_EXTERNAL_DIFF",
    "GIT_DIFF_OPTS",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_PAGER",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
];

/// Config keys that can trigger arbitrary command execution or recursive
/// submodule traversal from an untrusted `.git/config`. Passed via `-c`
/// before the subcommand so they override repository-local and included config.
const STATIC_GIT_OVERRIDES: &[(&str, &str)] = &[
    ("core.fsmonitor", "false"),
    ("core.pager", "cat"),
    ("core.hooksPath", NULL_DEVICE),
    ("core.attributesFile", ""),
    ("core.sshCommand", "false"),
    ("core.askPass", ""),
    ("core.editor", "false"),
    ("core.gitProxy", ""),
    // microsoft/git (Scalar, VFS for Git) runs this as a command on status;
    // upstream Git ignores the key.
    ("core.virtualFilesystem", ""),
    ("diff.external", ""),
    ("diff.submodule", "short"),
    ("status.submoduleSummary", "false"),
    ("log.showSignature", "false"),
    ("commit.gpgSign", "false"),
    ("tag.gpgSign", "false"),
    ("gpg.program", "false"),
    ("gpg.openpgp.program", "false"),
    ("gpg.x509.program", "false"),
    ("gpg.ssh.program", "false"),
    ("gpg.ssh.defaultKeyCommand", "false"),
    ("credential.helper", ""),
    ("protocol.allow", "never"),
    ("protocol.ext.allow", "never"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
];

/// Matches repository/included config keys whose arbitrary subsection names
/// cannot be overridden statically (e.g. `filter.<name>.clean`,
/// `diff.<name>.textconv`, `pager.<cmd>`, `gpg.<format>.program`,
/// `credential.<url>.helper`, `protocol.<scheme>.allow`,
/// `remote.<name>.vcs`/`uploadpack`/`receivepack`/`proxy`, `alias.*`).
/// Uses `.*` so even empty subsection names (`[filter ""]`) are neutralized.
const DANGEROUS_CONFIG_KEY_REGEX: &str = r"^(filter|diff|gpg)\..*\.(clean|smudge|process|required|textconv|command|cachetextconv|program|defaultkeycommand)$|^pager\.|^credential(\..*)?\.helper$|^protocol\..*\.allow$|^remote\..*\.(uploadpack|receivepack|vcs|proxy)$|^alias\.|^hook\.";

/// Matches repository-local/included config keys that could execute arbitrary
/// commands, hijack TLS/proxy transport, invoke remote helpers/submodules, or
/// load conditional includes during a user-initiated `git push` where global
/// user SSH/credential config is preserved.
///
/// Keys the push as dispatched cannot reach are not refused, so an ordinary
/// repository stays push-eligible: `gpg.*` (the push runs `--no-signed` with
/// `push.gpgSign=false`, so no signing program starts; per-repo SSH commit
/// signing sets `gpg.format`), `pager.*`, `core.pager` and `core.editor`
/// (`--no-pager`, `core.pager=cat`, and push opens no editor), aliases other
/// than `remote-*` (an alias never shadows the built-in `push`; `remote-<vcs>`
/// could stand in for a remote helper) and a plain `include.path` (the probe
/// reads with `--includes`, so every included key is inspected here).
/// Config-based hooks (`hook.*`) are refused: `core.hooksPath` does not turn
/// them off.
const UNSAFE_REPO_PUSH_CONFIG_REGEX: &str = r"^core\.(sshcommand|gitproxy|askpass|hookspath)$|^credential(\..*)?\.helper$|^remote\..*\.(receivepack|uploadpack|proxy|proxyauthmethod|vcs)$|^protocol(\..*)?\.allow$|^http(\..*)?\.(proxy|proxyauthmethod|sslverify|sslcainfo|sslcapath|sslcert|sslkey|sslkeytype|sslbackend|extraheader|cookiefile|savecookies|followredirects)$|^https\.|^push\.(gpgsign|recursesubmodules)$|^submodule\.recurse$|^filter\..*\.(clean|smudge|process)$|^alias\.remote-|^url\.|^includeif\..*\.path$|^hook\.";

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CodingGitFileStatus {
    pub path: String,
    pub index_status: String,
    pub worktree_status: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CodingGitStatusResult {
    pub workspace_root: String,
    pub repo_root: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: i64,
    pub behind: i64,
    pub clean: bool,
    pub staged: Vec<CodingGitFileStatus>,
    pub unstaged: Vec<CodingGitFileStatus>,
    pub untracked: Vec<CodingGitFileStatus>,
    pub conflicted: Vec<CodingGitFileStatus>,
    pub total: usize,
    pub truncated: bool,
    pub raw: Vec<String>,
    /// Entries whose path is not UTF-8, staged or conflicted: in no list a
    /// path is taken from, still counted by the commit guards.
    pub undecodable_staged: usize,
    pub undecodable_conflicted: usize,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CodingGitDiffStat {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
    pub binary: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CodingGitDiffResult {
    pub workspace_root: String,
    pub repo_root: String,
    pub staged: bool,
    pub paths: Vec<String>,
    pub file_count: usize,
    pub total_additions: u64,
    pub total_deletions: u64,
    pub stats: Vec<CodingGitDiffStat>,
    pub diff: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CodingGitStageResult {
    pub success: bool,
    pub workspace_root: String,
    pub repo_root: String,
    pub dry_run: bool,
    pub staged: bool,
    pub paths: Vec<String>,
    pub before: CodingGitStatusResult,
    pub after: Option<CodingGitStatusResult>,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CodingGitCommitResult {
    pub success: bool,
    pub workspace_root: String,
    pub repo_root: String,
    pub dry_run: bool,
    pub committed: bool,
    pub commit_hash: Option<String>,
    pub message: String,
    pub stdout: String,
    pub stderr: String,
    pub before: CodingGitStatusResult,
    pub after: Option<CodingGitStatusResult>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CodingGitLogEntry {
    pub hash: String,
    pub short_hash: String,
    pub author: String,
    pub date: String,
    pub subject: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CodingGitLogResult {
    pub workspace_root: String,
    pub repo_root: String,
    pub paths: Vec<String>,
    pub max_count: usize,
    pub commits: Vec<CodingGitLogEntry>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct CodingGitShowResult {
    pub workspace_root: String,
    pub repo_root: String,
    pub commit: String,
    pub hash: String,
    pub short_hash: String,
    pub author: String,
    pub date: String,
    pub subject: String,
    pub body: String,
    pub stats: Vec<CodingGitDiffStat>,
    pub total_additions: u64,
    pub total_deletions: u64,
    pub diff: String,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct CodingGitLogRequest {
    pub workspace_root: String,
    pub paths: Option<Vec<String>>,
    pub max_count: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct CodingGitShowRequest {
    pub workspace_root: String,
    pub commit: String,
    pub max_bytes: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct CodingGitDiffRequest {
    pub workspace_root: String,
    pub paths: Option<Vec<String>>,
    pub staged: bool,
    pub max_bytes: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct CodingGitStageRequest {
    pub workspace_root: String,
    pub paths: Vec<String>,
    pub dry_run: bool,
}

#[derive(Clone, Debug)]
pub struct CodingGitCommitRequest {
    pub workspace_root: String,
    pub message: String,
    pub dry_run: bool,
}

struct GitWorkspace {
    workspace_root: PathBuf,
    repo_root: PathBuf,
}

pub fn git_status(
    workspace_root: String,
    paths: Option<Vec<String>>,
) -> Result<CodingGitStatusResult, String> {
    git_status_with_sources(workspace_root, paths, SourceOverrides::default())
}

/// `git_status` reading the given config and attribute sources (tests).
fn git_status_with_sources(
    workspace_root: String,
    paths: Option<Vec<String>>,
    overrides: SourceOverrides<'_>,
) -> Result<CodingGitStatusResult, String> {
    let workspace = validate_git_workspace(&workspace_root)?;
    let pathspecs = normalize_optional_paths(&workspace.workspace_root, paths)?;
    let sources =
        resolve_outside_sources(&workspace.workspace_root, overrides, OutsidePurpose::Read)?;
    git_status_for_workspace(&workspace, &pathspecs, &sources.command_config())
}

pub fn git_diff(req: CodingGitDiffRequest) -> Result<CodingGitDiffResult, String> {
    git_diff_with_sources(req, SourceOverrides::default())
}

/// `git_diff` reading the given config and attribute sources (tests). The
/// diff reads the working tree as a plain `git diff` does: line-ending and
/// encoding config and the attributes outside the repository apply.
fn git_diff_with_sources(
    req: CodingGitDiffRequest,
    overrides: SourceOverrides<'_>,
) -> Result<CodingGitDiffResult, String> {
    let workspace = validate_git_workspace(&req.workspace_root)?;
    let pathspecs = normalize_optional_paths(&workspace.workspace_root, req.paths)?;
    let sources =
        resolve_outside_sources(&workspace.workspace_root, overrides, OutsidePurpose::Read)?;
    let outside_config = sources.command_config();
    let max_bytes = req
        .max_bytes
        .unwrap_or(DEFAULT_DIFF_BYTES)
        .min(MAX_DIFF_BYTES);

    let mut numstat_args = literal_git_args([
        "diff",
        "--numstat",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--ignore-submodules=dirty",
    ]);
    if req.staged {
        numstat_args.push("--cached".into());
    }
    append_pathspecs(&mut numstat_args, &pathspecs);
    let numstat = run_git_stdout_with_extra_config(
        &workspace.workspace_root,
        &numstat_args,
        &outside_config,
    )?;
    let stats = parse_numstat(&numstat);
    let file_count = stats.len();
    let total_additions = stats.iter().map(|stat| stat.additions).sum();
    let total_deletions = stats.iter().map(|stat| stat.deletions).sum();

    let mut diff_args = literal_git_args([
        "diff",
        "--patch",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--ignore-submodules=dirty",
    ]);
    if req.staged {
        diff_args.push("--cached".into());
    }
    append_pathspecs(&mut diff_args, &pathspecs);
    let diff_full =
        run_git_stdout_with_extra_config(&workspace.workspace_root, &diff_args, &outside_config)?;
    let (diff, truncated) = truncate_chars(&diff_full, max_bytes);

    Ok(CodingGitDiffResult {
        workspace_root: path_to_string(&workspace.workspace_root),
        repo_root: path_to_string(&workspace.repo_root),
        staged: req.staged,
        paths: pathspecs,
        file_count,
        total_additions,
        total_deletions,
        stats,
        diff,
        truncated,
    })
}

pub fn git_stage(req: CodingGitStageRequest) -> Result<CodingGitStageResult, String> {
    git_stage_with_sources(req, SourceOverrides::default())
}

/// `git_stage` reading the given config and attribute sources; the default
/// is what production reads.
fn git_stage_with_sources(
    req: CodingGitStageRequest,
    overrides: SourceOverrides<'_>,
) -> Result<CodingGitStageResult, String> {
    let workspace = validate_git_workspace(&req.workspace_root)?;
    let paths = normalize_required_paths(&workspace.workspace_root, req.paths)?;
    let sources =
        resolve_outside_sources(&workspace.workspace_root, overrides, OutsidePurpose::Stage)?;
    reject_disabled_filters_with_sources(&workspace.workspace_root, &paths, overrides, &sources)?;
    let outside_config = sources.command_config();
    let before = git_status_for_workspace(&workspace, &paths, &outside_config)?;

    if req.dry_run {
        return Ok(CodingGitStageResult {
            success: true,
            workspace_root: path_to_string(&workspace.workspace_root),
            repo_root: path_to_string(&workspace.repo_root),
            dry_run: true,
            staged: false,
            paths,
            before,
            after: None,
            message: "Git stage dry run completed; index was not changed.".to_string(),
        });
    }

    #[cfg(test)]
    if let Some(hook) = overrides.after_preflight {
        hook();
    }

    // Stage into a private copy of the index (`GIT_INDEX_FILE`), then re-check
    // the filter attributes of the exact paths the add touched before copying
    // only those entries into the real index under Git's own `index.lock`.
    // Repository `.gitattributes` and directory contents cannot be frozen for
    // `git add` across all Git versions, so checking the private index before
    // installing ensures neither a late attribute change nor a late file can
    // stage unfiltered bytes into the real index.
    let real_index_path = resolve_git_index_path(&workspace.repo_root)?;
    let index_dir = real_index_path
        .parent()
        .ok_or_else(|| "Failed to locate the git index directory".to_string())?;
    let private_index_path =
        index_dir.join(format!("index.aeroftp-{}", uuid::Uuid::new_v4().simple()));
    let private_index_guard = TempIndexGuard::new(private_index_path.clone());
    let had_index = copy_real_index_if_present(&real_index_path, &private_index_path)?;
    let baseline = if had_index {
        read_index_entries(&workspace.repo_root, Some(&private_index_path))?
    } else {
        BTreeMap::new()
    };

    // The add sees what a plain `git add` sees outside the repository: the
    // attributes outside it (system file, then `core.attributesFile`), the
    // effective conversion config and excludes file. Filters stay disabled:
    // the preflight above and the post-add check below refuse every path a
    // filter would touch. `core.splitIndex=false` keeps the private index
    // self-contained.
    let mut add_args = literal_git_args(["add"]);
    append_pathspecs(&mut add_args, &paths);
    let mut add_config = outside_config.clone();
    add_config.push(("core.splitIndex", OsString::from("false")));
    let index_env = [("GIT_INDEX_FILE", private_index_path.as_os_str())];
    let add_out = run_isolated_git_output_with_env_and_extra_config(
        &workspace.workspace_root,
        &add_args,
        &index_env,
        &add_config,
    )?;
    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr);
        return Err(format!(
            "git {} failed with exit code {}: {}",
            format_args_for_error(&add_args),
            exit_code(&add_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    let after_add = read_index_entries(&workspace.repo_root, Some(&private_index_path))?;
    let (changed_entries, removed_paths) = diff_index_entries(&baseline, &after_add);

    if !changed_entries.is_empty() {
        let changed_paths: BTreeSet<Vec<u8>> = changed_entries
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        reject_disabled_filters_for_candidates(
            &workspace.workspace_root,
            &changed_paths,
            overrides,
            &sources,
            Some(&private_index_path),
        )?;
    }

    #[cfg(test)]
    if let Some(hook) = overrides.before_install {
        hook();
    }

    if !changed_entries.is_empty() || !removed_paths.is_empty() {
        install_index_changes(
            &workspace.repo_root,
            &real_index_path,
            &baseline,
            &changed_entries,
            &removed_paths,
            &outside_config,
        )?;
    }

    drop(private_index_guard);
    let after = git_status_for_workspace(&workspace, &paths, &outside_config)?;

    Ok(CodingGitStageResult {
        success: true,
        workspace_root: path_to_string(&workspace.workspace_root),
        repo_root: path_to_string(&workspace.repo_root),
        dry_run: false,
        staged: true,
        paths,
        before,
        after: Some(after),
        message: "Git index updated for the requested path(s).".to_string(),
    })
}

pub fn git_commit(req: CodingGitCommitRequest) -> Result<CodingGitCommitResult, String> {
    git_commit_with_sources(req, SourceOverrides::default())
}

/// `git_commit` reading the given config and attribute sources for its
/// before and after status (tests).
fn git_commit_with_sources(
    req: CodingGitCommitRequest,
    overrides: SourceOverrides<'_>,
) -> Result<CodingGitCommitResult, String> {
    let workspace = validate_git_workspace(&req.workspace_root)?;
    let message = validate_commit_message(&req.message)?;
    // `sources` keeps the attributes snapshot alive while the config names it.
    let sources =
        resolve_outside_sources(&workspace.workspace_root, overrides, OutsidePurpose::Read)?;
    let outside_config = sources.command_config();
    let before = git_status_for_workspace(&workspace, &[], &outside_config)?;

    // A conflicted or staged path that is not UTF-8 counts here like any other.
    if !before.conflicted.is_empty() || before.undecodable_conflicted > 0 {
        return Ok(CodingGitCommitResult {
            success: false,
            workspace_root: path_to_string(&workspace.workspace_root),
            repo_root: path_to_string(&workspace.repo_root),
            dry_run: req.dry_run,
            committed: false,
            commit_hash: None,
            message: "Cannot commit while git has conflicted paths.".to_string(),
            stdout: String::new(),
            stderr: String::new(),
            before,
            after: None,
        });
    }

    if before.staged.is_empty() && before.undecodable_staged == 0 {
        return Ok(CodingGitCommitResult {
            success: false,
            workspace_root: path_to_string(&workspace.workspace_root),
            repo_root: path_to_string(&workspace.repo_root),
            dry_run: req.dry_run,
            committed: false,
            commit_hash: None,
            message: "No staged changes to commit. Use coding_git_stage first.".to_string(),
            stdout: String::new(),
            stderr: String::new(),
            before,
            after: None,
        });
    }

    if req.dry_run {
        return Ok(CodingGitCommitResult {
            success: true,
            workspace_root: path_to_string(&workspace.workspace_root),
            repo_root: path_to_string(&workspace.repo_root),
            dry_run: true,
            committed: false,
            commit_hash: None,
            message: "Git commit dry run completed; commit was not created.".to_string(),
            stdout: String::new(),
            stderr: String::new(),
            before,
            after: None,
        });
    }

    let identity_env = resolve_commit_identity_env(&workspace.workspace_root);
    let identity_refs: Vec<(&str, &str)> = identity_env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let output = run_isolated_git_output_with_env(
        &workspace.workspace_root,
        &[
            OsString::from("commit"),
            OsString::from("--no-verify"),
            OsString::from("--no-gpg-sign"),
            OsString::from("-m"),
            OsString::from(message.clone()),
        ],
        &identity_refs,
    )?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = sanitize_git_stderr(&String::from_utf8_lossy(&output.stderr));
        return Ok(CodingGitCommitResult {
            success: false,
            workspace_root: path_to_string(&workspace.workspace_root),
            repo_root: path_to_string(&workspace.repo_root),
            dry_run: false,
            committed: false,
            commit_hash: None,
            message: format!(
                "Git commit failed with exit code {}.",
                exit_code(&output.status)
            ),
            stdout,
            stderr,
            before,
            after: None,
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = sanitize_git_stderr(&String::from_utf8_lossy(&output.stderr));
    let commit_hash = run_git_stdout(
        &workspace.workspace_root,
        &str_git_args(["rev-parse", "HEAD"]),
    )
    .ok()
    .map(|hash| hash.trim().to_string())
    .filter(|hash| !hash.is_empty());
    let after = git_status_for_workspace(&workspace, &[], &outside_config)?;

    Ok(CodingGitCommitResult {
        success: true,
        workspace_root: path_to_string(&workspace.workspace_root),
        repo_root: path_to_string(&workspace.repo_root),
        dry_run: false,
        committed: true,
        commit_hash,
        message,
        stdout,
        stderr,
        before,
        after: Some(after),
    })
}

pub fn git_log(req: CodingGitLogRequest) -> Result<CodingGitLogResult, String> {
    let workspace = validate_git_workspace(&req.workspace_root)?;
    let paths = normalize_optional_paths(&workspace.workspace_root, req.paths)?;
    let max_count = req
        .max_count
        .unwrap_or(DEFAULT_LOG_COUNT)
        .clamp(1, MAX_LOG_COUNT);

    let mut args = literal_git_args([
        "log",
        "--no-color",
        "--no-show-signature",
        "--no-ext-diff",
        "--no-textconv",
    ]);
    args.push(format!("--max-count={}", max_count + 1).into());
    args.push(format!("--pretty=format:{LOG_FORMAT}").into());
    append_pathspecs(&mut args, &paths);

    let stdout = run_git_stdout(&workspace.workspace_root, &args)?;
    let mut commits = parse_log(&stdout);
    let truncated = commits.len() > max_count;
    commits.truncate(max_count);

    Ok(CodingGitLogResult {
        workspace_root: path_to_string(&workspace.workspace_root),
        repo_root: path_to_string(&workspace.repo_root),
        paths,
        max_count,
        commits,
        truncated,
    })
}

pub fn git_show(req: CodingGitShowRequest) -> Result<CodingGitShowResult, String> {
    let workspace = validate_git_workspace(&req.workspace_root)?;
    let commit = validate_git_ref(&req.commit)?;
    let max_bytes = req
        .max_bytes
        .unwrap_or(DEFAULT_DIFF_BYTES)
        .min(MAX_DIFF_BYTES);

    // Metadata (suppress diff); fields separated by unit separator.
    let meta_raw = run_git_stdout(
        &workspace.workspace_root,
        &str_git_args([
            "show",
            "-s",
            "--no-color",
            "--no-show-signature",
            "--no-ext-diff",
            "--no-textconv",
            "--pretty=format:%H%x1f%h%x1f%an%x1f%aI%x1f%s%x1f%b",
            &commit,
        ]),
    )?;
    let fields: Vec<&str> = meta_raw.split('\u{1f}').collect();
    if fields.len() < 6 {
        return Err(format!("Unexpected git show metadata for '{commit}'"));
    }

    let numstat = run_git_stdout(
        &workspace.workspace_root,
        &str_git_args([
            "show",
            "--numstat",
            "--no-color",
            "--no-show-signature",
            "--no-ext-diff",
            "--no-textconv",
            "--format=",
            &commit,
        ]),
    )?;
    let stats = parse_numstat(&numstat);
    let total_additions = stats.iter().map(|stat| stat.additions).sum();
    let total_deletions = stats.iter().map(|stat| stat.deletions).sum();

    let patch_raw = run_git_stdout(
        &workspace.workspace_root,
        &str_git_args([
            "show",
            "--patch",
            "--no-color",
            "--no-show-signature",
            "--no-ext-diff",
            "--no-textconv",
            "--format=",
            &commit,
        ]),
    )?;
    let (diff, truncated) = truncate_chars(patch_raw.trim_start_matches('\n'), max_bytes);

    Ok(CodingGitShowResult {
        workspace_root: path_to_string(&workspace.workspace_root),
        repo_root: path_to_string(&workspace.repo_root),
        commit,
        hash: fields[0].trim().to_string(),
        short_hash: fields[1].trim().to_string(),
        author: fields[2].to_string(),
        date: fields[3].trim().to_string(),
        subject: fields[4].to_string(),
        body: fields[5].trim_end().to_string(),
        stats,
        total_additions,
        total_deletions,
        diff,
        truncated,
    })
}

fn parse_log(stdout: &str) -> Vec<CodingGitLogEntry> {
    stdout
        .lines()
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\u{1f}').collect();
            if fields.len() < 5 {
                return None;
            }
            Some(CodingGitLogEntry {
                hash: fields[0].to_string(),
                short_hash: fields[1].to_string(),
                author: fields[2].to_string(),
                date: fields[3].to_string(),
                subject: fields[4].to_string(),
            })
        })
        .collect()
}

/// Validate a git commit-ish reference. Refs may contain '/', '~', '^', etc.,
/// but a leading '-' could inject a flag, so reject it along with control
/// characters, whitespace, and over-length input.
fn validate_git_ref(reference: &str) -> Result<String, String> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err("commit reference cannot be empty".to_string());
    }
    if trimmed.len() > MAX_GIT_REF_LEN {
        return Err(format!(
            "commit reference exceeds {MAX_GIT_REF_LEN} characters"
        ));
    }
    if trimmed.starts_with('-') {
        return Err("commit reference cannot start with '-'".to_string());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("commit reference cannot contain whitespace or control characters".to_string());
    }
    Ok(trimmed.to_string())
}

/// Strip Windows verbatim path prefixes (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\host\share` -> `\\host\share`) returned by `std::fs::canonicalize`
/// so relative `Path::join("../...")` and MinGW `git --git-dir` work on Windows.
pub(crate) fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        let is_drive = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\';
        if is_drive {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// Canonicalize `path` and remove Windows `\\?\` verbatim prefixes so joined
/// relative gitdir/worktree targets and JSON paths stay portable.
pub(crate) fn canonicalize_plain(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(|canonical| strip_windows_verbatim_prefix(&canonical))
}

/// Join a relative git target (which Git writes with forward slashes even on
/// Windows, e.g. `../.git/modules/submod`) onto `base`.
fn join_git_relative(base: &Path, target: &str) -> PathBuf {
    let target_path = Path::new(target);
    if target_path.is_absolute() {
        return target_path.to_path_buf();
    }
    #[cfg(windows)]
    {
        base.join(target.replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        base.join(target_path)
    }
}

fn validate_git_workspace(root: &str) -> Result<GitWorkspace, String> {
    validate_path_native(Path::new(root), "workspace_root")?;
    let workspace_root =
        canonicalize_plain(Path::new(root)).map_err(|e| format!("Resolve workspace root: {e}"))?;
    if !workspace_root.is_dir() {
        return Err(format!(
            "Workspace root is not a directory: {}",
            workspace_root.display()
        ));
    }

    let (repo_root, git_dir) = resolve_git_roots(&workspace_root)?;

    if !repo_root.starts_with(&workspace_root) {
        return Err(format!(
            "Git repository root '{}' is outside the declared workspace root '{}'",
            repo_root.display(),
            workspace_root.display()
        ));
    }
    validate_git_dir_link(&workspace_root, &repo_root, &git_dir)?;

    Ok(GitWorkspace {
        workspace_root,
        repo_root,
    })
}

/// Validate a directory opened for read-only git context inspection (such as
/// `context_intelligence::get_git_context` or `github_check_local_sync`).
/// Accepts either a repository root (same containment guarantee as
/// `validate_git_workspace`) or a genuine subdirectory of a non-dangerous parent
/// repository whose `.git` directory belongs to that parent rather than being
/// redirected outward by `core.worktree`.
pub(crate) fn validate_git_context_root(
    canonical_dir: &Path,
    allow_parent_repo: bool,
) -> Result<PathBuf, String> {
    validate_path_native(canonical_dir, "path")?;
    if !canonical_dir.is_dir() {
        return Err(format!(
            "Git context path is not a directory: {}",
            canonical_dir.display()
        ));
    }

    let (repo_root, git_dir) = resolve_git_roots(canonical_dir)?;

    if repo_root.starts_with(canonical_dir) {
        validate_git_dir_link(canonical_dir, &repo_root, &git_dir)?;
        return Ok(repo_root);
    }

    if allow_parent_repo && canonical_dir.starts_with(&repo_root) {
        if is_dangerous_root(&path_to_string(&repo_root)) {
            return Err(format!(
                "Refusing git context for dangerous parent repository root '{}'",
                repo_root.display()
            ));
        }
        // A `.git` inside `canonical_dir` (or any intermediate ancestor strictly
        // below `repo_root`) whose toplevel jumped up to a parent directory is a
        // `core.worktree` or sibling-gitfile escape, never a legitimate subdir.
        if git_dir.starts_with(canonical_dir)
            || has_intermediate_dotgit(canonical_dir, &repo_root)
            || !dotgit_resolves_to(&repo_root, &git_dir)
        {
            return Err(format!(
                "Git repository root '{}' escaped outside workspace directory '{}'",
                repo_root.display(),
                canonical_dir.display()
            ));
        }
        validate_git_dir_link(&repo_root, &repo_root, &git_dir)?;
        return Ok(repo_root);
    }

    Err(format!(
        "Git repository root '{}' is outside the declared directory '{}'",
        repo_root.display(),
        canonical_dir.display()
    ))
}

fn resolve_git_roots(dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let repo_root_raw = run_git_stdout(dir, &str_git_args(["rev-parse", "--show-toplevel"]))?;
    let repo_root =
        canonicalize_plain(Path::new(repo_root_raw.trim_end_matches(&['\r', '\n'][..])))
            .map_err(|e| format!("Resolve git repository root: {e}"))?;
    validate_path_native(&repo_root, "repo_root")?;

    let git_dir_raw = run_git_stdout(dir, &str_git_args(["rev-parse", "--absolute-git-dir"]))?;
    let git_dir = canonicalize_plain(Path::new(git_dir_raw.trim_end_matches(&['\r', '\n'][..])))
        .map_err(|e| format!("Resolve git directory: {e}"))?;
    validate_path_native(&git_dir, "git_dir")?;

    Ok((repo_root, git_dir))
}

/// Ensure an external `git_dir` (referenced via a `.git` file) is either inside
/// `scope_root` or mutually linked to `repo_root` (a real linked worktree or
/// submodule). Blocks forged `.git` files pointing at unrelated repositories.
fn validate_git_dir_link(
    scope_root: &Path,
    repo_root: &Path,
    git_dir: &Path,
) -> Result<(), String> {
    if git_dir.starts_with(scope_root) {
        return Ok(());
    }
    if is_verified_linked_worktree(repo_root, git_dir)
        || is_verified_submodule_git_dir(repo_root, git_dir)
    {
        return Ok(());
    }
    Err(format!(
        "Git directory '{}' lies outside '{}' and is not a verified linked worktree or submodule",
        git_dir.display(),
        scope_root.display()
    ))
}

fn is_verified_linked_worktree(repo_root: &Path, git_dir: &Path) -> bool {
    let Ok(raw_backpointer) = std::fs::read_to_string(git_dir.join("gitdir")) else {
        return false;
    };
    let trimmed = raw_backpointer.trim();
    if trimmed.is_empty() {
        return false;
    }
    let resolved = join_git_relative(git_dir, trimmed);
    let Ok(canonical_back) = canonicalize_plain(&resolved) else {
        return false;
    };
    let Ok(expected_dotgit) = canonicalize_plain(&repo_root.join(".git")) else {
        return false;
    };
    canonical_back == expected_dotgit
}

/// Return `true` if `canonical_dir` or any directory strictly between
/// `canonical_dir` and `repo_root` owns its own `.git` entry. A genuine
/// subdirectory of a parent repository has no `.git` entry of its own.
fn has_intermediate_dotgit(canonical_dir: &Path, repo_root: &Path) -> bool {
    let mut cursor = Some(canonical_dir);
    while let Some(dir) = cursor {
        if dir == repo_root {
            return false;
        }
        if dir.join(".git").symlink_metadata().is_ok() {
            return true;
        }
        cursor = dir.parent();
    }
    true
}

/// Confirm `repo_root/.git` actually exists and resolves to `git_dir` (either
/// directly as a directory or via a `gitdir:` file). Blocks forged parent
/// worktrees synthesized via `core.worktree` from a sibling directory.
fn dotgit_resolves_to(repo_root: &Path, git_dir: &Path) -> bool {
    let dotgit = repo_root.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&dotgit) else {
        return false;
    };
    if meta.is_dir() || (meta.file_type().is_symlink() && dotgit.is_dir()) {
        return canonicalize_plain(&dotgit).is_ok_and(|canonical| canonical == git_dir);
    }
    let Ok(raw) = std::fs::read_to_string(&dotgit) else {
        return false;
    };
    let Some(target) = raw.lines().next().and_then(|l| l.strip_prefix("gitdir:")) else {
        return false;
    };
    let target = target.trim();
    if target.is_empty() {
        return false;
    }
    let resolved = join_git_relative(repo_root, target);
    canonicalize_plain(&resolved).is_ok_and(|canonical| canonical == git_dir)
}

fn is_verified_submodule_git_dir(repo_root: &Path, git_dir: &Path) -> bool {
    let mut cmd = base_isolated_git_command(git_dir);
    cmd.args(["--no-pager", "-c", "core.fsmonitor=false", "--git-dir"])
        .arg(git_dir)
        .args(["config", "--includes", "--get", "core.worktree"]);
    let Ok(output) = cmd.output() else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let candidate = join_git_relative(git_dir, trimmed);
    canonicalize_plain(&candidate).is_ok_and(|canonical| canonical == repo_root)
}

fn git_status_for_workspace(
    workspace: &GitWorkspace,
    paths: &[String],
    outside_config: &[(&str, OsString)],
) -> Result<CodingGitStatusResult, String> {
    // Quoting forced on: every byte outside ASCII then arrives as an octal
    // escape `unquote_git_path` reads back exactly. Off, git printed a name's
    // bytes raw, and the lossy UTF-8 read turned one that is not UTF-8 into
    // `�`, the name of another file.
    let mut args = str_git_args(["-c", "core.quotepath=true"]);
    args.extend(literal_git_args([
        "status",
        "--porcelain=v1",
        "--branch",
        "--untracked-files=all",
        "--no-renames",
        "--ignore-submodules=dirty",
    ]));
    append_pathspecs(&mut args, paths);
    let status =
        run_git_stdout_with_extra_config(&workspace.workspace_root, &args, outside_config)?;
    let head = run_git_stdout(
        &workspace.workspace_root,
        &str_git_args(["rev-parse", "--verify", "--quiet", "--short", "HEAD"]),
    )
    .ok()
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty());
    Ok(parse_status(
        &status,
        path_to_string(&workspace.workspace_root),
        path_to_string(&workspace.repo_root),
        head,
    ))
}

fn parse_status(
    status: &str,
    workspace_root: String,
    repo_root: String,
    head: Option<String>,
) -> CodingGitStatusResult {
    let mut branch = None;
    let mut upstream = None;
    let mut ahead = 0;
    let mut behind = 0;
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut untracked = Vec::new();
    let mut conflicted = Vec::new();
    let mut raw = Vec::new();
    let mut total = 0;
    let mut undecodable = false;
    let mut undecodable_staged = 0;
    let mut undecodable_conflicted = 0;

    for line in status.lines().filter(|line| !line.is_empty()) {
        if let Some(branch_line) = line.strip_prefix("## ") {
            let parsed = parse_branch_line(branch_line);
            branch = parsed.0;
            upstream = parsed.1;
            ahead = parsed.2;
            behind = parsed.3;
            continue;
        }

        raw.push(line.to_string());
        total += 1;
        if line.len() < 3 {
            continue;
        }

        let mut chars = line.chars();
        let index = chars.next().unwrap_or(' ');
        let worktree = chars.next().unwrap_or(' ');
        // After the two status characters and their separator, counted as
        // characters, never bytes, and decoded from git's quoting: a quoted
        // path handed back to `git_stage` named another literal path.
        let rest = chars.as_str();
        // A name that is not UTF-8 has no `String` that names it: it stays in
        // `raw` as git printed it, and in no list a path is staged from.
        let Some(path) = unquote_git_path(rest.strip_prefix(' ').unwrap_or(rest)) else {
            undecodable = true;
            if is_conflicted(index, worktree) {
                undecodable_conflicted += 1;
            } else if index != ' ' && index != '?' {
                undecodable_staged += 1;
            }
            continue;
        };
        let entry = CodingGitFileStatus {
            path,
            index_status: index.to_string(),
            worktree_status: worktree.to_string(),
        };

        if is_conflicted(index, worktree) {
            conflicted.push(entry);
        } else if index == '?' && worktree == '?' {
            untracked.push(entry);
        } else {
            if index != ' ' {
                staged.push(entry.clone());
            }
            if worktree != ' ' {
                unstaged.push(entry);
            }
        }
    }

    let clean = !undecodable
        && staged.is_empty()
        && unstaged.is_empty()
        && untracked.is_empty()
        && conflicted.is_empty();
    let truncated = raw.len() > 100;
    if truncated {
        raw.truncate(100);
    }

    CodingGitStatusResult {
        workspace_root,
        repo_root,
        branch,
        head,
        upstream,
        ahead,
        behind,
        clean,
        staged,
        unstaged,
        untracked,
        conflicted,
        total,
        truncated,
        raw,
        undecodable_staged,
        undecodable_conflicted,
    }
}

fn parse_branch_line(line: &str) -> (Option<String>, Option<String>, i64, i64) {
    let mut ahead = 0;
    let mut behind = 0;
    let mut body = line.trim();

    if let Some((prefix, suffix)) = body.split_once(" [") {
        body = prefix.trim();
        let hints = suffix.trim_end_matches(']');
        for part in hints.split(',').map(str::trim) {
            if let Some(value) = part.strip_prefix("ahead ") {
                ahead = value.parse().unwrap_or(0);
            } else if let Some(value) = part.strip_prefix("behind ") {
                behind = value.parse().unwrap_or(0);
            }
        }
    }

    if let Some(rest) = body.strip_prefix("No commits yet on ") {
        return (Some(rest.to_string()), None, ahead, behind);
    }

    if let Some((local, remote)) = body.split_once("...") {
        (
            Some(local.to_string()),
            Some(remote.to_string()),
            ahead,
            behind,
        )
    } else {
        (Some(body.to_string()), None, ahead, behind)
    }
}

fn is_conflicted(index: char, worktree: char) -> bool {
    index == 'U'
        || worktree == 'U'
        || matches!(
            (index, worktree),
            ('A', 'A') | ('D', 'D') | ('A', 'U') | ('U', 'A') | ('D', 'U') | ('U', 'D')
        )
}

fn parse_numstat(numstat: &str) -> Vec<CodingGitDiffStat> {
    numstat
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let additions_raw = parts.next()?;
            let deletions_raw = parts.next()?;
            let path = parts.next()?.to_string();
            let binary = additions_raw == "-" || deletions_raw == "-";
            Some(CodingGitDiffStat {
                path,
                additions: additions_raw.parse().unwrap_or(0),
                deletions: deletions_raw.parse().unwrap_or(0),
                binary,
            })
        })
        .collect()
}

fn normalize_optional_paths(
    workspace_root: &Path,
    paths: Option<Vec<String>>,
) -> Result<Vec<String>, String> {
    match paths {
        Some(paths) => normalize_required_paths(workspace_root, paths),
        None => Ok(Vec::new()),
    }
}

fn normalize_required_paths(
    workspace_root: &Path,
    paths: Vec<String>,
) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Err("'paths' array cannot be empty".to_string());
    }
    if paths.len() > MAX_GIT_PATHS {
        return Err(format!(
            "Too many git paths: {} (max {})",
            paths.len(),
            MAX_GIT_PATHS
        ));
    }

    let mut normalized = Vec::with_capacity(paths.len());
    for path in paths {
        normalized.push(normalize_pathspec(workspace_root, &path)?);
    }
    Ok(normalized)
}

fn normalize_pathspec(workspace_root: &Path, raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("paths[]: path is empty".to_string());
    }
    if raw.len() > 4096 {
        return Err("paths[]: path exceeds 4096 characters".to_string());
    }
    if raw.contains('\0') {
        return Err("paths[]: path contains null bytes".to_string());
    }

    let path = Path::new(raw);
    // Native components on both branches: on Unix `draft\..\notes.txt` is
    // one literal file name, whether it is spelled relative or absolute.
    let relative = if path.is_absolute() || raw.starts_with('/') {
        validate_path_native(path, "paths[]")?;
        let absolute = canonicalize_existing_or_parent(path)?;
        absolute
            .strip_prefix(workspace_root)
            .map_err(|_| format!("Path is outside workspace root: {raw}"))?
            .to_path_buf()
    } else {
        let rel = normalize_relative_path(path)?;
        let resolved = workspace_root.join(&rel);
        validate_path_native(&resolved, "paths[]")?;
        rel
    };

    let display = crate::sync::normalize_relative_key(&relative.to_string_lossy())
        .trim_matches('/')
        .to_string();
    if display.is_empty() || display == "." {
        return Err("paths[]: workspace root cannot be staged as a path".to_string());
    }
    Ok(display)
}

fn normalize_relative_path(path: &Path) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err("paths[]: path traversal ('..') not allowed".to_string())
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("paths[]: absolute path could not be normalized".to_string())
            }
        }
    }
    Ok(out)
}

fn canonicalize_existing_or_parent(path: &Path) -> Result<PathBuf, String> {
    if path.exists() {
        return canonicalize_plain(path).map_err(|e| format!("Resolve path: {e}"));
    }

    let parent = path
        .parent()
        .ok_or_else(|| format!("Path has no parent: {}", path.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("Path has no filename: {}", path.display()))?;
    let parent = canonicalize_plain(parent).map_err(|e| format!("Resolve path parent: {e}"))?;
    Ok(parent.join(file_name))
}

fn validate_commit_message(message: &str) -> Result<String, String> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return Err("'message' cannot be empty".to_string());
    }
    if trimmed.len() > 10_000 {
        return Err("'message' exceeds 10000 characters".to_string());
    }
    if trimmed.contains('\0') {
        return Err("'message' contains null bytes".to_string());
    }
    Ok(trimmed.to_string())
}

fn literal_git_args<const N: usize>(args: [&str; N]) -> Vec<OsString> {
    let mut out = vec![OsString::from("--literal-pathspecs")];
    out.extend(args.into_iter().map(OsString::from));
    out
}

fn str_git_args<const N: usize>(args: [&str; N]) -> Vec<OsString> {
    args.into_iter().map(OsString::from).collect()
}

fn append_pathspecs(args: &mut Vec<OsString>, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    args.push("--".into());
    args.extend(paths.iter().map(OsString::from));
}

fn run_git_stdout(root: &Path, args: &[OsString]) -> Result<String, String> {
    let output = run_git_output(root, args)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "git {} failed with exit code {}: {}",
            format_args_for_error(args),
            exit_code(&output.status),
            sanitize_git_stderr(&stderr)
        ))
    }
}

/// `run_git_stdout` with extra `-c` entries after the isolation overrides.
fn run_git_stdout_with_extra_config(
    root: &Path,
    args: &[OsString],
    extra_config: &[(&str, OsString)],
) -> Result<String, String> {
    let output = run_isolated_git_output_with_extra_config(root, args, extra_config)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "git {} failed with exit code {}: {}",
            format_args_for_error(args),
            exit_code(&output.status),
            sanitize_git_stderr(&stderr)
        ))
    }
}

fn run_git_output(root: &Path, args: &[OsString]) -> Result<std::process::Output, String> {
    run_isolated_git_output(root, args)
}

/// Run `git` inside `root` with full config/environment isolation so an
/// untrusted repository's `.git/config`, `.gitattributes`, or `.git/hooks`
/// cannot execute shell commands (`core.fsmonitor`, `filter.*.clean`/`.process`,
/// `diff.*.textconv`/`.command`, `core.hooksPath`, `gpg.program`, `core.pager`).
pub(crate) fn run_isolated_git_output(
    root: &Path,
    args: &[OsString],
) -> Result<std::process::Output, String> {
    run_isolated_git_output_with_env(root, args, &[])
}

fn build_isolated_git_command(
    root: &Path,
    args: &[OsString],
    extra_env: &[(&str, &str)],
) -> Result<Command, String> {
    let os_env: Vec<(&str, &OsStr)> = extra_env.iter().map(|(k, v)| (*k, OsStr::new(v))).collect();
    build_isolated_git_command_with_extra_config(root, args, &os_env, &[])
}

fn build_isolated_git_command_with_extra_config(
    root: &Path,
    args: &[OsString],
    extra_env: &[(&str, &OsStr)],
    extra_config: &[(&str, OsString)],
) -> Result<Command, String> {
    let dynamic_overrides = collect_dynamic_config_overrides(root)?;

    let mut cmd = base_isolated_git_command(root);
    cmd.env("GIT_CONFIG_COUNT", dynamic_overrides.len().to_string());
    for (idx, (key, value)) in dynamic_overrides.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{idx}"), key);
        cmd.env(format!("GIT_CONFIG_VALUE_{idx}"), value);
    }
    for (key, value) in extra_env {
        cmd.env(key, value);
    }

    cmd.arg("--no-pager");
    for (key, value) in STATIC_GIT_OVERRIDES {
        cmd.arg("-c").arg(format!("{key}={value}"));
    }
    // Also mirror dynamic overrides as `-c` when the key has no `=` or newline
    // so Git versions older than 2.31 (before GIT_CONFIG_COUNT) stay protected.
    for (key, value) in &dynamic_overrides {
        if !key.contains('=') && !key.contains('\n') && !key.contains('\r') {
            cmd.arg("-c").arg(format!("{key}={value}"));
        }
    }
    for (key, value) in extra_config {
        let mut entry = OsString::from(format!("{key}="));
        entry.push(value);
        cmd.arg("-c").arg(entry);
    }
    cmd.args(args);
    #[cfg(test)]
    tests::record_isolated_git_command(&cmd);
    Ok(cmd)
}

/// Run a read-only, transport-free Git metadata command (e.g. `remote -v`,
/// `remote get-url --push --all`) using the same config scope hierarchy
/// (`system` + `global` + `repo`) that user-initiated `git push` observes,
/// while keeping every executable/transport override strictly neutralized.
pub(crate) fn run_effective_config_only_git_output(
    root: &Path,
    args: &[OsString],
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<std::process::Output, String> {
    let dynamic_overrides = collect_dynamic_config_overrides(root)?;

    let mut cmd = crate::hidden_command("git");
    cmd.current_dir(root);
    for var in STRIPPED_GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GIT_SSH_COMMAND", "false")
        .env("GIT_EXTERNAL_DIFF", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_PROTOCOL_FROM_USER", "0");
    if let Some(override_path) = global_config_override {
        cmd.env("GIT_CONFIG_GLOBAL", override_path);
    }
    apply_config_scope_overrides(&mut cmd, global_config_override, system_config_override);

    cmd.env("GIT_CONFIG_COUNT", dynamic_overrides.len().to_string());
    for (idx, (key, value)) in dynamic_overrides.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{idx}"), key);
        cmd.env(format!("GIT_CONFIG_VALUE_{idx}"), value);
    }

    cmd.arg("--no-pager");
    for (key, value) in STATIC_GIT_OVERRIDES {
        cmd.arg("-c").arg(format!("{key}={value}"));
    }
    for (key, value) in &dynamic_overrides {
        if !key.contains('=') && !key.contains('\n') && !key.contains('\r') {
            cmd.arg("-c").arg(format!("{key}={value}"));
        }
    }
    cmd.args(args);
    cmd.output().map_err(map_git_spawn_error)
}

/// Point the global and system config scopes at test fixtures when given.
/// An explicit system fixture is read even when the caller's environment
/// exports `GIT_CONFIG_NOSYSTEM`; with only a global fixture the system scope
/// is turned off so no machine config reaches a test. With neither, the
/// ambient scopes stay exactly as an ordinary `git` command sees them.
fn apply_config_scope_overrides(
    cmd: &mut Command,
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) {
    if let Some(override_path) = global_config_override {
        cmd.env("GIT_CONFIG_GLOBAL", override_path);
    }
    if let Some(override_path) = system_config_override {
        cmd.env_remove("GIT_CONFIG_NOSYSTEM");
        cmd.env("GIT_CONFIG_SYSTEM", override_path);
    } else if global_config_override.is_some() {
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    }
}

/// Read `key` the way an ordinary Git command resolves it: system, global and
/// repository scopes in Git's own order, includes followed, last value wins.
/// Only a config parse runs: no filter, hook, helper or transport. A key set
/// to an empty value is `Some(empty)`, because Git honours it as such (an
/// empty repository `core.attributesFile` turns the global file off); an
/// absent key is `None`.
pub(crate) fn read_effective_git_config_entry(
    root: &Path,
    key: &str,
    value_type: Option<&str>,
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<Option<Vec<u8>>, String> {
    let mut cmd =
        effective_config_read_command(root, global_config_override, system_config_override);
    if let Some(ty) = value_type {
        cmd.args(["--type", ty]);
    }
    cmd.args(["--null", "--get", key]);
    parse_config_get_output(cmd.output().map_err(map_git_spawn_error)?, key)
}

/// Every value of `key` in the effective config, in Git's scope order, for a
/// key Git reads as a list (`branch.<name>.merge`). Empty when absent.
pub(crate) fn read_effective_git_config_all(
    root: &Path,
    key: &str,
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<Vec<Vec<u8>>, String> {
    let mut cmd =
        effective_config_read_command(root, global_config_override, system_config_override);
    cmd.args(["--null", "--get-all", key]);
    let output = cmd.output().map_err(map_git_spawn_error)?;
    match output.status.code() {
        Some(1) => Ok(Vec::new()),
        // `--null` ends every value with NUL, the empty one included.
        Some(0) => Ok(output
            .stdout
            .strip_suffix(&[0])
            .map(|body| body.split(|&b| b == 0).map(<[u8]>::to_vec).collect())
            .unwrap_or_default()),
        _ => Err(format!(
            "Failed to read git config '{key}' ({}): the value is invalid or the config could not be read",
            exit_code(&output.status)
        )),
    }
}

/// `git config --includes` over the effective scopes (system, global,
/// repository), with nothing but a config parse able to run.
fn effective_config_read_command(
    root: &Path,
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Command {
    let mut cmd = crate::hidden_command("git");
    cmd.current_dir(root);
    for var in STRIPPED_GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_PROTOCOL_FROM_USER", "0");
    apply_config_scope_overrides(&mut cmd, global_config_override, system_config_override);
    cmd.args([
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "config",
        "--includes",
    ]);
    cmd
}

/// One `git config --null --get` answer: `None` for an absent key, the value
/// bytes (possibly empty) otherwise, an error for anything else.
fn parse_config_get_output(
    output: std::process::Output,
    key: &str,
) -> Result<Option<Vec<u8>>, String> {
    match output.status.code() {
        Some(1) => Ok(None),
        Some(0) => Ok(Some(
            output
                .stdout
                .strip_suffix(&[0])
                .unwrap_or(&output.stdout)
                .to_vec(),
        )),
        // Git echoes an invalid value in its diagnostic, and a config value
        // can be a secret: the error names the key and the exit code only.
        _ => Err(format!(
            "Failed to read git config '{key}' ({}): the value is invalid or the config could not be read",
            exit_code(&output.status)
        )),
    }
}

fn run_isolated_git_output_with_env(
    root: &Path,
    args: &[OsString],
    extra_env: &[(&str, &str)],
) -> Result<std::process::Output, String> {
    let mut cmd = build_isolated_git_command(root, args, extra_env)?;
    let output = cmd.output().map_err(map_git_spawn_error)?;
    Ok(redact_isolated_config_values(root, &[], output))
}

/// `run_isolated_git_output` with extra `-c` entries after the isolation
/// overrides, stdin closed.
fn run_isolated_git_output_with_extra_config(
    root: &Path,
    args: &[OsString],
    extra_config: &[(&str, OsString)],
) -> Result<std::process::Output, String> {
    run_isolated_git_output_with_env_and_extra_config(root, args, &[], extra_config)
}

fn run_isolated_git_output_with_env_and_extra_config(
    root: &Path,
    args: &[OsString],
    extra_env: &[(&str, &OsStr)],
    extra_config: &[(&str, OsString)],
) -> Result<std::process::Output, String> {
    let mut cmd =
        build_isolated_git_command_with_extra_config(root, args, extra_env, extra_config)?;
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(map_git_spawn_error)?;
    Ok(redact_isolated_config_values(root, extra_config, output))
}

/// Config values shorter than this are left in Git's messages: a secret is
/// longer, and short values (`true`, `main`) are words the message needs.
const REDACT_MIN_CONFIG_VALUE_LEN: usize = 8;

/// Filter the stderr of a failed isolated child: config values of at least
/// `REDACT_MIN_CONFIG_VALUE_LEN` bytes reported by `git config --list` (run
/// with the same isolation and `-c` entries) are replaced by `<redacted>`
/// wherever they occur verbatim. A credential-free URL under a URL key is
/// kept (`To https://...`), and nothing is replaced if the follow-up listing
/// fails.
fn redact_isolated_config_values(
    root: &Path,
    extra_config: &[(&str, OsString)],
    mut output: std::process::Output,
) -> std::process::Output {
    if output.status.success() || output.stderr.is_empty() {
        return output;
    }
    let listed = build_isolated_git_command_with_extra_config(
        root,
        &str_git_args(["config", "--includes", "--null", "--list"]),
        &[],
        extra_config,
    )
    .ok()
    .and_then(|mut cmd| cmd.stdin(Stdio::null()).output().ok())
    .filter(|listed| listed.status.success());
    if let Some(listed) = listed {
        output.stderr = redact_config_values(&output.stderr, &listed.stdout);
    }
    output
}

/// `stderr` with verbatim occurrences of values in `config_list` (`git config
/// --null --list` output) of at least `REDACT_MIN_CONFIG_VALUE_LEN` bytes
/// replaced by `<redacted>`, longest first; credential-free URLs under URL
/// keys are kept.
pub(crate) fn redact_config_values(stderr: &[u8], config_list: &[u8]) -> Vec<u8> {
    let mut values: Vec<&[u8]> = config_list
        .split(|&b| b == 0)
        .filter_map(|entry| {
            let at = entry.iter().position(|&b| b == b'\n')?;
            Some((&entry[..at], &entry[at + 1..]))
        })
        .filter(|(key, value)| {
            value.len() >= REDACT_MIN_CONFIG_VALUE_LEN
                && !(is_url_config_key(key) && is_credential_free_url(value))
        })
        .map(|(_, value)| value)
        .collect();
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    values.dedup();
    let mut text = stderr.to_vec();
    for value in values {
        let mut out = Vec::with_capacity(text.len());
        let mut rest = text.as_slice();
        while let Some(at) = rest.windows(value.len()).position(|window| window == value) {
            out.extend_from_slice(&rest[..at]);
            out.extend_from_slice(b"<redacted>");
            rest = &rest[at + value.len()..];
        }
        out.extend_from_slice(rest);
        text = out;
    }
    text
}

/// Whether `key` holds a URL (`remote.<name>.url`, `url.<base>.insteadOf`,
/// `http.proxy`, ...): only such a value is kept when it is a URL with no
/// credential, so a `name:token` secret under another key is never taken for
/// an scp-like URL.
fn is_url_config_key(key: &[u8]) -> bool {
    let name = key.rsplit(|&b| b == b'.').next().unwrap_or(key);
    [
        &b"url"[..],
        b"pushurl",
        b"insteadof",
        b"pushinsteadof",
        b"proxy",
    ]
    .iter()
    .any(|url_name| name.eq_ignore_ascii_case(url_name))
}

/// A URL (`scheme://...`, or scp-like `user@host:path`) that carries no
/// password, query or fragment, so nothing in it is a secret.
fn is_credential_free_url(value: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(value) else {
        return false;
    };
    if text.contains(['?', '#', ' ', '\n']) {
        return false;
    }
    if let Some((scheme, rest)) = text.split_once("://") {
        let authority = rest.split('/').next().unwrap_or("");
        return !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            && !authority.contains('@');
    }
    // scp-like: `[user@]host:path`, the user part a name, never `user:pass`.
    match text.split_once(':') {
        // `user:password@host[:port]` splits the same way, with `@` after
        // the first colon: that is a credential, not a path.
        Some((host, path)) => {
            !path.is_empty()
                && !host.is_empty()
                && !host.contains('/')
                && !path.contains('@')
                && host.matches('@').count() <= 1
        }
        None => false,
    }
}

fn run_isolated_git_output_with_stdin(
    root: &Path,
    args: &[OsString],
    stdin_bytes: &[u8],
) -> Result<std::process::Output, String> {
    run_isolated_git_output_with_stdin_and_extra_config(root, args, stdin_bytes, &[])
}

fn run_isolated_git_output_with_stdin_and_extra_config(
    root: &Path,
    args: &[OsString],
    stdin_bytes: &[u8],
    extra_config: &[(&str, OsString)],
) -> Result<std::process::Output, String> {
    run_isolated_git_output_with_stdin_env_and_extra_config(
        root,
        args,
        stdin_bytes,
        &[],
        extra_config,
    )
}

fn run_isolated_git_output_with_stdin_env_and_extra_config(
    root: &Path,
    args: &[OsString],
    stdin_bytes: &[u8],
    extra_env: &[(&str, &OsStr)],
    extra_config: &[(&str, OsString)],
) -> Result<std::process::Output, String> {
    let mut cmd =
        build_isolated_git_command_with_extra_config(root, args, extra_env, extra_config)?;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(map_git_spawn_error)?;
    let stdin = child.stdin.take();
    std::thread::scope(|s| {
        let writer = stdin.map(|mut pipe| s.spawn(move || pipe.write_all(stdin_bytes)));
        let out = child.wait_with_output().map_err(map_git_spawn_error)?;
        if let Some(handle) = writer {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e))
                    if e.kind() == std::io::ErrorKind::BrokenPipe && !out.status.success() => {}
                Ok(Err(e)) => return Err(format!("Failed to write to git stdin: {e}")),
                Err(_) => return Err("Git stdin writer thread panicked".to_string()),
            }
        }
        Ok(out)
    })
    .map(|out| redact_isolated_config_values(root, extra_config, out))
}

fn base_isolated_git_command(root: &Path) -> Command {
    let mut cmd = crate::hidden_command("git");
    cmd.current_dir(root);
    for var in STRIPPED_GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GIT_SSH_COMMAND", "false")
        .env("GIT_EXTERNAL_DIFF", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_PROTOCOL_FROM_USER", "0");
    cmd
}

/// Inspect repository and included git config (pure config parse, never runs
/// hooks, filters, or fsmonitor) and build overriding key/value pairs for every
/// dynamic subsection key (`filter.<name>.*`, `diff.<name>.*`, `pager.*`,
/// `gpg.<fmt>.program`, `credential.<url>.helper`, `protocol.<scheme>.allow`,
/// `remote.<name>.(uploadpack|receivepack|vcs|proxy)`, `alias.*`).
fn collect_dynamic_config_overrides(root: &Path) -> Result<Vec<(String, String)>, String> {
    let mut probe = base_isolated_git_command(root);
    probe.args([
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.pager=cat",
        "config",
        "--includes",
        "--name-only",
        "--null",
        "--get-regexp",
        DANGEROUS_CONFIG_KEY_REGEX,
    ]);
    let output = probe.output().map_err(map_git_spawn_error)?;
    match output.status.code() {
        Some(1) => return Ok(Vec::new()),
        Some(0) => {}
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "Refusing git operation: failed to inspect repository config ({}): {}",
                exit_code(&output.status),
                sanitize_git_stderr(&stderr)
            ));
        }
    }

    let mut overrides: BTreeMap<String, String> = BTreeMap::new();
    for raw_key in output.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let key = std::str::from_utf8(raw_key).map_err(|_| {
            "Refusing git repository with non-UTF-8 executable config key".to_string()
        })?;
        // Config-based hooks (`hook.<name>.command`) run outside
        // `core.hooksPath`, and no override value is known to disable them on
        // every Git that has them: refuse instead of guessing.
        if key.starts_with("hook.") {
            return Err(
                "Refusing git operation: repository config defines config-based hooks (hook.*), which AeroFTP cannot disable. Run this Git command from your terminal if you configured them."
                    .to_string(),
            );
        }
        let override_val = if key.starts_with("protocol.") && key.ends_with(".allow") {
            "never"
        } else if key.starts_with("pager.")
            || key.starts_with("gpg.")
            || key.starts_with("alias.")
            || key.ends_with(".required")
            || key.ends_with(".cachetextconv")
        {
            "false"
        } else {
            ""
        };
        overrides.insert(key.to_string(), override_val.to_string());

        // Neutralizing a filter driver whose `required = true` is set would
        // cause git to error unless `required` is also forced false.
        if let Some(prefix) = key
            .strip_suffix(".clean")
            .or_else(|| key.strip_suffix(".smudge"))
            .or_else(|| key.strip_suffix(".process"))
        {
            if prefix.starts_with("filter.") {
                overrides.insert(format!("{prefix}.required"), "false".to_string());
            }
        }
        if let Some(prefix) = key.strip_suffix(".textconv") {
            if prefix.starts_with("diff.") {
                overrides.insert(format!("{prefix}.cachetextconv"), "false".to_string());
            }
        }
    }

    Ok(overrides.into_iter().collect())
}

/// The stage preflight with the global config file given (tests).
#[cfg(test)]
fn reject_disabled_filters_for_stage_with_global_config(
    workspace_root: &Path,
    paths: &[String],
    global_config_override: Option<&Path>,
) -> Result<(), String> {
    reject_disabled_filters_for_stage_with_config(
        workspace_root,
        paths,
        global_config_override,
        None,
    )
}

#[cfg(test)]
fn reject_disabled_filters_for_stage_with_config(
    workspace_root: &Path,
    paths: &[String],
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<(), String> {
    reject_disabled_filters_for_stage_with_sources(
        workspace_root,
        paths,
        global_config_override,
        system_config_override,
        Some(tests::absent_system_attributes()),
    )
}

/// The preflight with every attribute and config source explicit: the config
/// overrides stand in for the global and system config files, and
/// `system_attributes_override` for the location of the system
/// gitattributes file (`None`: ask Git, as production does).
#[cfg(test)]
fn reject_disabled_filters_for_stage_with_sources(
    workspace_root: &Path,
    paths: &[String],
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
    system_attributes_override: Option<&Path>,
) -> Result<(), String> {
    let overrides = SourceOverrides {
        global_config: global_config_override,
        system_config: system_config_override,
        system_attributes: system_attributes_override,
        ..SourceOverrides::default()
    };
    let sources = resolve_outside_sources(workspace_root, overrides, OutsidePurpose::Stage)?;
    reject_disabled_filters_with_sources(workspace_root, paths, overrides, &sources)
}

/// What a plain Git command reads from outside the repository and the
/// isolated child does not (it runs without the system and global config and
/// without the system attributes file), resolved once per operation so the
/// child sees the same: the attributes outside the repository, the
/// line-ending and encoding config that changes what Git reads from the
/// working tree, the excludes file, and (for reads) `attr.tree`.
struct OutsideSources {
    /// A snapshot of the system gitattributes file and the effective
    /// `core.attributesFile`, in that order, or `None` when neither exists.
    attributes_file: Option<PathBuf>,
    /// Keeps the snapshot alive while the operation runs.
    _attributes_snapshot: Option<tempfile::NamedTempFile>,
    /// Effective `core.attributesFile` (or XDG default) before joining with
    /// the system file; kept so the pre-2.42 system-attributes oracle can run
    /// the native side against the exact same global file.
    effective_attributes_file: Option<PathBuf>,
    /// Where Git reads the system gitattributes file, whether or not it
    /// exists; kept so tests can check the lookup production makes.
    #[cfg_attr(not(test), allow(dead_code))]
    system_attributes_location: Option<PathBuf>,
    /// True when the system attributes path came from the pre-2.42 fallback
    /// (Git did not answer `git var GIT_ATTR_SYSTEM`), so staging verifies
    /// the snapshot against Git's own reading in a scratch repo.
    system_attributes_from_fallback: bool,
    /// Config entries the child needs besides the attributes file.
    config: Vec<(&'static str, OsString)>,
}

/// Why the outside sources are read: a stage refuses what its preflight
/// cannot follow (`attr.tree`), a read passes it on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutsidePurpose {
    Stage,
    Read,
}

/// The config scopes and system attributes file to read, for tests; the
/// default is what production reads.
#[derive(Clone, Copy, Default)]
struct SourceOverrides<'a> {
    global_config: Option<&'a Path>,
    system_config: Option<&'a Path>,
    /// The location of the system gitattributes file, existing or not.
    system_attributes: Option<&'a Path>,
    #[cfg(test)]
    after_preflight: Option<&'a (dyn Fn() + Sync)>,
    #[cfg(test)]
    before_install: Option<&'a (dyn Fn() + Sync)>,
}

impl OutsideSources {
    fn attributes_config(&self) -> Vec<(&'static str, OsString)> {
        self.attributes_file
            .iter()
            .map(|path| ("core.attributesFile", path.as_os_str().to_os_string()))
            .collect()
    }

    /// Everything the child needs: the attributes file and the config.
    fn command_config(&self) -> Vec<(&'static str, OsString)> {
        let mut config = self.attributes_config();
        config.extend(self.config.iter().cloned());
        config
    }
}

/// Git skips an attributes file of this size or larger (`ATTR_MAX_FILE_SIZE`).
const GIT_ATTR_MAX_FILE_SIZE: u64 = 100 * 1024 * 1024;

/// Config keys that change the bytes Git reads from the working tree for a
/// path without a filter: line endings and working-tree encoding.
const CONVERSION_KEYS: [&str; 4] = [
    "core.autocrlf",
    "core.eol",
    "core.safecrlf",
    "core.checkRoundtripEncoding",
];

/// Whether `value` is one Git's boolean parser accepts
/// (`git_parse_maybe_bool`): the words case-insensitively, the empty value,
/// or an integer as `git_parse_int` reads it (`strtoimax` in base 0, so
/// leading blanks, a sign, octal and hex, then an optional `k`/`m`/`g`, the
/// result within `int`).
fn is_git_bool_text(value: &str) -> bool {
    parse_git_bool(value).is_some()
}

/// The value Git's boolean parser gives `value`, `None` when it refuses it
/// (see `is_git_bool_text`).
pub(crate) fn parse_git_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => return Some(true),
        "" | "false" | "no" | "off" => return Some(false),
        _ => {}
    }
    let text = value.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (negative, text) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let (radix, digits) =
        if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            (16, hex)
        } else if text.len() > 1 && text.starts_with('0') {
            (8, &text[1..])
        } else {
            (10, text)
        };
    let end = digits
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(digits.len());
    let (number, unit) = digits.split_at(end);
    // `0` alone, or followed by a unit, is octal with no digits after it.
    if number.is_empty() && radix != 8 {
        return None;
    }
    let factor: i128 = match unit.to_ascii_lowercase().as_str() {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => return None,
    };
    let Ok(magnitude) = i128::from_str_radix(if number.is_empty() { "0" } else { number }, radix)
    else {
        return None;
    };
    // A product past any range Git accepts is refused, as Git refuses it.
    let value = (if negative { -magnitude } else { magnitude }).checked_mul(factor)?;
    (i128::from(i32::MIN)..=i128::from(i32::MAX))
        .contains(&value)
        .then_some(value != 0)
}

/// Config entries in Git's order: each name and its value, `None` for a bare key.
type ConfigList = Vec<(String, Option<Vec<u8>>)>;

/// The effective config as `git config --includes --null --list` gives it,
/// in Git's order (system, global, repository): each entry's name and its
/// value, `None` for a bare key (`[core] autocrlf`, which Git reads as true).
fn read_effective_config_list(
    root: &Path,
    overrides: SourceOverrides<'_>,
) -> Result<ConfigList, String> {
    let mut cmd =
        effective_config_read_command(root, overrides.global_config, overrides.system_config);
    cmd.args(["--null", "--list"]).stdin(Stdio::null());
    let output = cmd.output().map_err(map_git_spawn_error)?;
    if !output.status.success() {
        return Err(format!(
            "Failed to read git config ({}): the config could not be read",
            exit_code(&output.status)
        ));
    }
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| match entry.iter().position(|&b| b == b'\n') {
            Some(at) => (
                String::from_utf8_lossy(&entry[..at]).into_owned(),
                Some(entry[at + 1..].to_vec()),
            ),
            None => (String::from_utf8_lossy(entry).into_owned(), None),
        })
        .collect())
}

/// The last (winning) entry of `key` in `list`: `None` when absent,
/// `Some(None)` when bare.
fn last_config_entry<'a>(list: &'a ConfigList, key: &str) -> Option<&'a Option<Vec<u8>>> {
    list.iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value)
}

/// The effective conversion config, each value checked the way Git parses
/// it so an invalid one refuses here, with no value in the message, instead
/// of in the child's diagnostic (which would echo it). A bare boolean is
/// true and a bare `core.eol` unset, as Git reads them; a bare
/// `core.checkRoundtripEncoding` makes Git die, so it refuses.
fn resolve_conversion_config(list: &ConfigList) -> Result<Vec<(&'static str, OsString)>, String> {
    let mut config = Vec::new();
    for key in CONVERSION_KEYS {
        let invalid = || format!("Refusing the Git operation: invalid value for {key}.");
        let value = match last_config_entry(list, key) {
            None => continue,
            Some(None) if matches!(key, "core.autocrlf" | "core.safecrlf") => "true".to_string(),
            // A bare `core.eol` is unset for Git, as an empty value is.
            Some(None) if key == "core.eol" => String::new(),
            Some(None) => return Err(invalid()),
            Some(Some(raw)) => String::from_utf8(raw.clone()).map_err(|_| invalid())?,
        };
        if value.contains(['\n', '\r', '\0']) {
            return Err(invalid());
        }
        let valid = match key {
            "core.autocrlf" => value.eq_ignore_ascii_case("input") || is_git_bool_text(&value),
            "core.safecrlf" => value.eq_ignore_ascii_case("warn") || is_git_bool_text(&value),
            // Git reads any other `core.eol` value as unset, and the encoding
            // list as free text.
            _ => true,
        };
        if !valid {
            return Err(invalid());
        }
        config.push((key, OsString::from(value)));
    }
    Ok(config)
}

/// The effective `core.excludesFile` for the child, `~` expanded by Git: an
/// empty value is passed on (Git then reads no excludes file); unset, or an
/// `:(optional)` path that does not exist, leaves the child on Git's default
/// (`$XDG_CONFIG_HOME/git/ignore`, which it reads on its own); a bare key
/// makes Git die, so it refuses.
fn resolve_excludes_config(
    root: &Path,
    list: &ConfigList,
) -> Result<Option<(&'static str, OsString)>, String> {
    let key = "core.excludesFile";
    match resolve_path_config(root, list, key)? {
        None => Ok(None),
        Some(path) => Ok(Some((key, os_bytes_to_pathbuf(&path)?.into_os_string()))),
    }
}

/// The effective value of the path key `key` as Git reads it: the last value
/// in scope order decides, `~` expanded. An `:(optional)` path that does not
/// exist leaves the key unset even when an earlier scope set it (where
/// `git config --type=path --get` would fall back to that earlier value).
/// `None` is unset, an empty value turns the file off, a bare key refuses
/// (Git dies on it).
fn resolve_path_config(
    root: &Path,
    list: &ConfigList,
    key: &str,
) -> Result<Option<Vec<u8>>, String> {
    match last_config_entry(list, key) {
        None => Ok(None),
        Some(None) => Err(format!("Refusing the Git operation: {key} has no value.")),
        Some(Some(raw)) if raw.is_empty() => Ok(Some(Vec::new())),
        Some(Some(raw)) => {
            // Git's own path interpretation of this one value: a probe key
            // no file holds, with the value as its typed default.
            let mut cmd = effective_config_read_command(root, None, None);
            cmd.args(["--file", NULL_DEVICE, "--type", "path", "--default"])
                .arg(os_bytes_to_pathbuf(raw)?.into_os_string())
                .args(["--null", "--get", "aeroftp.path-probe"]);
            parse_config_get_output(cmd.output().map_err(map_git_spawn_error)?, key)
        }
    }
}

/// The UTF-8 byte order mark Git skips once at the start of an attributes file.
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// One attributes source as Git reads it: absent or unreadable is skipped
/// (Git warns and goes on), a file over Git's size limit refuses (Git would
/// skip it, so a snapshot could not stand in for it). A symlink is followed,
/// as Git follows it. One leading UTF-8 byte order mark is dropped, as Git
/// drops it at the start of each file; a second one stays, as for Git.
fn read_attributes_source(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() >= GIT_ATTR_MAX_FILE_SIZE => Err(
            "Refusing the Git operation: a gitattributes file is larger than Git reads."
                .to_string(),
        ),
        Ok(meta) if meta.is_file() => Ok(std::fs::read(path).ok().map(|bytes| {
            bytes
                .strip_prefix(UTF8_BOM)
                .map(<[u8]>::to_vec)
                .unwrap_or(bytes)
        })),
        _ => Ok(None),
    }
}

/// The outside attributes snapshot: the sources joined in order. When a source
/// does not end in LF, `\r\n` is appended before the next source: Git's file
/// reader (`strbuf_getline`) strips LF and at most one preceding CR, so a line
/// ending in CR at EOF stays with its terminal CR intact (same byte count and
/// same 2048-byte line-limit behavior as when read alone). Git drops one byte
/// order mark at the start of the file it reads, so when the joined sources
/// still begin with one (a second mark in the first source, part of its first
/// pattern) the snapshot opens with one more and Git reads them verbatim;
/// otherwise nothing is added and the snapshot has their size. A snapshot Git
/// would skip for its size refuses.
fn attributes_snapshot_bytes(sources: Vec<Vec<u8>>) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    for source in sources {
        if source.is_empty() {
            continue;
        }
        if bytes.is_empty() {
            bytes = source;
            continue;
        }
        if !bytes.ends_with(b"\n") {
            bytes.extend_from_slice(b"\r\n");
        }
        bytes.extend(source);
    }
    if bytes.starts_with(UTF8_BOM) {
        bytes.splice(0..0, UTF8_BOM.iter().copied());
    }
    if bytes.len() as u64 >= GIT_ATTR_MAX_FILE_SIZE {
        return Err(
            "Refusing the Git operation: the gitattributes files are larger than Git reads."
                .to_string(),
        );
    }
    Ok(bytes)
}

/// Resolve what a plain Git command reads from outside the repository (see
/// `OutsideSources`). A global or system `attr.tree` (Git 2.40+) moves where
/// attributes are read from: a read passes it on, a stage refuses it because
/// the preflight's scratch-repository disambiguation does not follow it.
fn resolve_outside_sources(
    root: &Path,
    overrides: SourceOverrides<'_>,
    purpose: OutsidePurpose,
) -> Result<OutsideSources, String> {
    let list = read_effective_config_list(root, overrides)?;
    let mut config = resolve_conversion_config(&list)?;
    config.extend(resolve_excludes_config(root, &list)?);
    match (last_config_entry(&list, "attr.tree"), purpose) {
        (None, _) => {}
        (Some(_), OutsidePurpose::Stage) => {
            return Err(
                "Refusing coding_git_stage: attr.tree is set, so attributes come from a tree this check does not read. Stage from your terminal."
                    .to_string(),
            );
        }
        (Some(None), OutsidePurpose::Read) => {
            return Err("Refusing the Git operation: attr.tree has no value.".to_string());
        }
        (Some(Some(tree)), OutsidePurpose::Read) => {
            let tree = String::from_utf8(tree.clone())
                .ok()
                .filter(|tree| !tree.contains(['\n', '\r', '\0']))
                .ok_or_else(|| {
                    "Refusing the Git operation: invalid value for attr.tree.".to_string()
                })?;
            config.push(("attr.tree", OsString::from(tree)));
        }
    }

    let effective = resolve_effective_attributes_file(root, &list, overrides)?;
    let (system_location, system_from_fallback) = match overrides.system_attributes {
        Some(path) => (Some(path.to_path_buf()), false),
        None => resolve_system_attributes_location(root)?,
    };
    // The child keeps `GIT_ATTR_NOSYSTEM`, so both sources go in one
    // snapshot, system lines first: both match from the top of the worktree
    // and later lines win, which is Git's precedence between them. A
    // snapshot also fixes the content the preflight checks and the add
    // reads to the same bytes.
    let mut sources = Vec::new();
    for path in system_location.iter().chain(effective.iter()) {
        if let Some(bytes) = read_attributes_source(path)? {
            sources.push(bytes);
        }
    }
    let (attributes_file, snapshot) = if sources.is_empty() {
        (None, None)
    } else {
        let bytes = attributes_snapshot_bytes(sources)?;
        let write_failed = |e: std::io::Error| {
            format!("Refusing the Git operation: failed to prepare the gitattributes snapshot: {e}")
        };
        let mut snapshot = tempfile::Builder::new()
            .prefix("aeroftp-gitattributes-")
            .tempfile()
            .map_err(write_failed)?;
        snapshot.write_all(&bytes).map_err(write_failed)?;
        snapshot.flush().map_err(write_failed)?;
        (Some(snapshot.path().to_path_buf()), Some(snapshot))
    };
    Ok(OutsideSources {
        attributes_file,
        _attributes_snapshot: snapshot,
        effective_attributes_file: effective,
        system_attributes_location: system_location,
        system_attributes_from_fallback: system_from_fallback,
        config,
    })
}

/// Remove a temporary index or lock file on drop unless disarmed after commit.
struct TempIndexGuard(Option<PathBuf>);

impl TempIndexGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// One entry from `git ls-files --stage -z`, including whether Git marks it
/// `CE_INTENT_TO_ADD` (`git add -N`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexEntry {
    mode: String,
    oid: String,
    stage: u8,
    intent_to_add: bool,
}

const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

fn index_lock_path(real_index: &Path) -> PathBuf {
    let mut os = real_index.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn resolve_git_index_path(repo_root: &Path) -> Result<PathBuf, String> {
    let raw = run_git_stdout(
        repo_root,
        &str_git_args(["rev-parse", "--git-path", "index"]),
    )?;
    let trimmed = raw.trim_end_matches(&['\r', '\n'][..]);
    if trimmed.is_empty() {
        return Err("Failed to resolve git index path".to_string());
    }
    let path = PathBuf::from(trimmed);
    Ok(if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    })
}

fn copy_real_index_if_present(real_index: &Path, private_index: &Path) -> Result<bool, String> {
    match std::fs::File::open(real_index) {
        Ok(mut src) => {
            let src_meta = src
                .metadata()
                .map_err(|e| format!("Failed to stat git index: {e}"))?;
            let mut dst = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(private_index)
                .map_err(|e| format!("Failed to prepare private git index: {e}"))?;
            std::io::copy(&mut src, &mut dst)
                .map_err(|e| format!("Failed to copy git index: {e}"))?;
            dst.flush()
                .map_err(|e| format!("Failed to flush private git index: {e}"))?;
            drop(dst);
            // Preserve the real index's mtime so Git's racy-git check sees the
            // same index timestamp: a newer mtime on the copy would make Git
            // trust stale stat cache entries for same-second, same-size edits.
            let mtime = filetime::FileTime::from_last_modification_time(&src_meta);
            filetime::set_file_mtime(private_index, mtime)
                .map_err(|e| format!("Failed to preserve private git index timestamp: {e}"))?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("Failed to read git index: {e}")),
    }
}

fn parse_ls_files_stage(stdout: &[u8]) -> Result<BTreeMap<Vec<u8>, Vec<IndexEntry>>, String> {
    let mut map: BTreeMap<Vec<u8>, Vec<IndexEntry>> = BTreeMap::new();
    for record in stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let Some(tab_pos) = record.iter().position(|&b| b == b'\t') else {
            return Err("Failed to parse git index entry: missing path separator".to_string());
        };
        let meta = std::str::from_utf8(&record[..tab_pos])
            .map_err(|_| "Failed to parse git index entry metadata".to_string())?;
        let mut parts = meta.split_whitespace();
        let (Some(mode), Some(oid), Some(stage_str), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("Failed to parse git index entry fields".to_string());
        };
        let stage: u8 = stage_str
            .parse()
            .map_err(|_| "Failed to parse git index stage".to_string())?;
        let path = record[tab_pos + 1..].to_vec();
        map.entry(path).or_default().push(IndexEntry {
            mode: mode.to_string(),
            oid: oid.to_string(),
            stage,
            intent_to_add: false,
        });
    }
    for entries in map.values_mut() {
        entries.sort_by_key(|e| e.stage);
    }
    Ok(map)
}

fn read_index_entries(
    repo_root: &Path,
    index_file: Option<&Path>,
) -> Result<BTreeMap<Vec<u8>, Vec<IndexEntry>>, String> {
    let env_storage: Vec<(&str, &OsStr)> = index_file
        .map(|p| vec![("GIT_INDEX_FILE", p.as_os_str())])
        .unwrap_or_default();
    let out = run_isolated_git_output_with_env_and_extra_config(
        repo_root,
        &literal_git_args(["ls-files", "--stage", "--full-name", "-z"]),
        &env_storage,
        &[],
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Failed to inspect git index ({}): {}",
            exit_code(&out.status),
            sanitize_git_stderr(&stderr)
        ));
    }
    let mut map = parse_ls_files_stage(&out.stdout)?;
    if map.is_empty() {
        return Ok(map);
    }
    // `ls-files --stage` omits the `CE_INTENT_TO_ADD` flag (`git add -N`):
    // comparing the cached index against Git's virtual empty tree with
    // `--ita-invisible-in-index` lists every non-ITA entry (blobs, symlinks,
    // gitlinks, and unmerged stages), so any stage-0 entry absent from that
    // set is intent-to-add.
    let empty_tree = match map.values().flatten().next().map(|e| e.oid.len()) {
        Some(40) => EMPTY_TREE_SHA1,
        Some(64) => EMPTY_TREE_SHA256,
        _ => return Err("Failed to determine git object hash format".to_string()),
    };
    let ita_out = run_isolated_git_output_with_env_and_extra_config(
        repo_root,
        &str_git_args([
            "diff-index",
            "--cached",
            "--no-renames",
            "--name-only",
            "-z",
            "--ita-invisible-in-index",
            empty_tree,
        ]),
        &env_storage,
        &[],
    )?;
    if !ita_out.status.success() {
        let stderr = String::from_utf8_lossy(&ita_out.stderr);
        return Err(format!(
            "Failed to inspect intent-to-add git index entries ({}): {}",
            exit_code(&ita_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }
    let non_ita_paths: BTreeSet<&[u8]> = ita_out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .collect();
    for (path, entries) in &mut map {
        if !non_ita_paths.contains(path.as_slice()) {
            for entry in entries {
                if entry.stage == 0 {
                    entry.intent_to_add = true;
                }
            }
        }
    }
    Ok(map)
}

type IndexEntryChanges = (Vec<(Vec<u8>, Vec<IndexEntry>)>, Vec<Vec<u8>>);

fn diff_index_entries(
    baseline: &BTreeMap<Vec<u8>, Vec<IndexEntry>>,
    after: &BTreeMap<Vec<u8>, Vec<IndexEntry>>,
) -> IndexEntryChanges {
    let mut changed = Vec::new();
    let mut removed = Vec::new();
    for (path, entries) in after {
        if baseline.get(path) != Some(entries) {
            changed.push((path.clone(), entries.clone()));
        }
    }
    for path in baseline.keys() {
        if !after.contains_key(path) {
            removed.push(path.clone());
        }
    }
    (changed, removed)
}

/// Atomically install `changed` and `removed` into `real_index` under Git's
/// own `<index>.lock`. While holding the lock, re-reads the current real index
/// and refuses if any path we are about to modify or delete diverged from
/// `baseline` (preserving concurrent same-path updates). Applies the delta to
/// a temporary copy of the current index (never invoking `update-index` on the
/// locked real index itself, so concurrent updates to unrelated paths survive)
/// and commits it atomically via `rename(copy, lock)` then `rename(lock, real)`.
fn install_index_changes(
    repo_root: &Path,
    real_index: &Path,
    baseline: &BTreeMap<Vec<u8>, Vec<IndexEntry>>,
    changed: &[(Vec<u8>, Vec<IndexEntry>)],
    removed: &[Vec<u8>],
    outside_config: &[(&str, OsString)],
) -> Result<(), String> {
    let index_dir = real_index
        .parent()
        .ok_or_else(|| "Failed to locate the git index directory".to_string())?;
    let lock_path = index_lock_path(real_index);
    let lock_file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(
                "Refusing coding_git_stage: the git index is locked by another process."
                    .to_string(),
            );
        }
        Err(e) => {
            return Err(format!("Failed to lock git index: {e}"));
        }
    };
    // Close the handle immediately while keeping the lock file on disk so
    // Windows allows replacing the lock file during atomic commit.
    drop(lock_file);
    let mut lock_guard = TempIndexGuard::new(lock_path.clone());

    let staging_copy = index_dir.join(format!(
        "index.aeroftp-install-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let mut staging_guard = TempIndexGuard::new(staging_copy.clone());
    let had_current = copy_real_index_if_present(real_index, &staging_copy)?;
    let current = if had_current {
        read_index_entries(repo_root, Some(&staging_copy))?
    } else {
        BTreeMap::new()
    };

    for (path, _) in changed {
        if current.get(path) != baseline.get(path) {
            return Err(
                "Refusing coding_git_stage: the git index changed concurrently for a selected path. Retry staging."
                    .to_string(),
            );
        }
    }
    for path in removed {
        if current.get(path) != baseline.get(path) {
            return Err(
                "Refusing coding_git_stage: the git index changed concurrently for a selected path. Retry staging."
                    .to_string(),
            );
        }
    }

    let mut stdin_buf = Vec::new();
    for (path, entries) in changed {
        for entry in entries {
            let _ = write!(stdin_buf, "{} {} {}\t", entry.mode, entry.oid, entry.stage);
            stdin_buf.extend_from_slice(path);
            stdin_buf.push(0);
        }
    }
    if !removed.is_empty() {
        let oid_len = baseline
            .values()
            .flatten()
            .next()
            .map(|e| e.oid.len())
            .unwrap_or(40);
        let null_oid = "0".repeat(oid_len);
        for path in removed {
            let _ = write!(stdin_buf, "0 {null_oid} 0\t");
            stdin_buf.extend_from_slice(path);
            stdin_buf.push(0);
        }
    }
    let mut upd_config = outside_config.to_vec();
    upd_config.push(("core.splitIndex", OsString::from("false")));
    let staging_env = [("GIT_INDEX_FILE", staging_copy.as_os_str())];
    let out = run_isolated_git_output_with_stdin_env_and_extra_config(
        repo_root,
        &str_git_args(["update-index", "-z", "--index-info"]),
        &stdin_buf,
        &staging_env,
        &upd_config,
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "git update-index failed with exit code {}: {}",
            exit_code(&out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    if let Ok(file) = std::fs::File::open(&staging_copy) {
        let _ = file.sync_all();
    }
    std::fs::rename(&staging_copy, &lock_path)
        .map_err(|e| format!("Failed to stage updated git index into lock file: {e}"))?;
    staging_guard.disarm();
    std::fs::rename(&lock_path, real_index)
        .map_err(|e| format!("Failed to publish updated git index: {e}"))?;
    lock_guard.disarm();
    Ok(())
}

/// Refuse `coding_git_stage` (both real and dry-run) if any concrete file
/// selected by `paths` (including directory expansion, respecting the
/// ignore rules a plain `git add` reads) carries an active git `filter`
/// attribute (such as `filter=lfs`), from the repository's attributes or
/// those outside it in `sources` (the system file and the effective
/// `core.attributesFile`), including a driver literally named `unset`.
/// Staging with filters disabled would silently write raw uncleaned bytes
/// into the index instead of the expected filter output. `overrides` names
/// the config scopes the driver lookup reads (`None`: production's).
fn reject_disabled_filters_with_sources(
    workspace_root: &Path,
    paths: &[String],
    overrides: SourceOverrides<'_>,
    sources: &OutsideSources,
) -> Result<(), String> {
    let mut ls_args = literal_git_args([
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
    ]);
    append_pathspecs(&mut ls_args, paths);
    let ls_out = run_isolated_git_output_with_extra_config(
        workspace_root,
        &ls_args,
        &sources.command_config(),
    )?;
    if !ls_out.status.success() {
        let stderr = String::from_utf8_lossy(&ls_out.stderr);
        return Err(format!(
            "Refusing coding_git_stage: failed to expand paths for filter check ({}): {}",
            exit_code(&ls_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    let mut candidates: BTreeSet<Vec<u8>> = ls_out
        .stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| entry.to_vec())
        .collect();

    // Also include explicit non-directory paths so missing or newly named
    // literal paths are still checked against `.gitattributes`.
    for raw in paths {
        if !workspace_root.join(raw).is_dir() {
            candidates.insert(raw.as_bytes().to_vec());
        }
    }

    if candidates.is_empty() {
        return Ok(());
    }

    reject_disabled_filters_for_candidates(workspace_root, &candidates, overrides, sources, None)
}

fn reject_disabled_filters_for_candidates(
    workspace_root: &Path,
    candidates: &BTreeSet<Vec<u8>>,
    overrides: SourceOverrides<'_>,
    sources: &OutsideSources,
    index_file: Option<&Path>,
) -> Result<(), String> {
    if candidates.is_empty() {
        return Ok(());
    }
    let global_config_override = overrides.global_config;
    let system_config_override = overrides.system_config;

    let mut stdin_buf = Vec::new();
    for entry in candidates {
        stdin_buf.extend_from_slice(entry);
        stdin_buf.push(0);
    }

    // On Git before 2.42, `git var GIT_ATTR_SYSTEM` is unavailable and the
    // system attributes path came from the fallback. Verify in a scratch copy
    // of the repository's own attributes that Git's native reading matches
    // our snapshot for every candidate path.
    if sources.system_attributes_from_fallback {
        let (scratch, ignore_case) =
            mirror_repo_attributes_to_scratch(workspace_root, index_file, false)?;
        verify_system_attributes_oracle(
            scratch.path(),
            ignore_case.as_deref(),
            sources.effective_attributes_file.as_deref(),
            false,
            sources.attributes_file.as_deref(),
            &stdin_buf,
        )?;
    }

    // `git check-attr` is purely metadata-only and never executes filters,
    // hooks, fsmonitor, or transports. It reads the attributes Git itself
    // would read outside the repository (`OutsideSources`), so filters they
    // select are detected and refused before `git add` touches the index.
    let attr_file = sources.attributes_file.clone();
    let extra_cfg = sources.attributes_config();
    let env_storage: Vec<(&str, &OsStr)> = index_file
        .map(|p| vec![("GIT_INDEX_FILE", p.as_os_str())])
        .unwrap_or_default();

    let attr_out = run_isolated_git_output_with_stdin_env_and_extra_config(
        workspace_root,
        &str_git_args(["check-attr", "--stdin", "-z", "filter"]),
        &stdin_buf,
        &env_storage,
        &extra_cfg,
    )?;
    if !attr_out.status.success() {
        let stderr = String::from_utf8_lossy(&attr_out.stderr);
        return Err(format!(
            "Refusing coding_git_stage: failed to inspect gitattributes filters ({}): {}",
            exit_code(&attr_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    let mut drivers = BTreeMap::new();
    let mut ambiguous_paths = Vec::new();
    let mut blocked: Vec<String> = Vec::new();
    for (path_bytes, value_bytes) in checked_filter_values(&attr_out.stdout, candidates.iter())? {
        if matches!(value_bytes, b"unset" | b"unspecified") {
            let driver = if value_bytes == b"unset" {
                "unset"
            } else {
                "unspecified"
            };
            let configured = drivers.entry(driver).or_insert_with(|| {
                has_configured_filter_driver(
                    workspace_root,
                    driver,
                    global_config_override,
                    system_config_override,
                )
            });
            if *configured.as_ref().map_err(Clone::clone)? {
                ambiguous_paths.push((path_bytes, value_bytes));
            }
            continue;
        }
        let path_str = String::from_utf8_lossy(path_bytes);
        let filter_str = String::from_utf8_lossy(value_bytes);
        if blocked.len() < 10 {
            blocked.push(format!("{path_str} (filter={filter_str})"));
        }
    }

    if !ambiguous_paths.is_empty() {
        let disambiguated = disambiguate_ambiguous_filter_attrs_native(
            workspace_root,
            &ambiguous_paths,
            attr_file.as_deref(),
            index_file,
        )?;
        for entry in disambiguated {
            if blocked.len() < 10 {
                blocked.push(entry);
            }
        }
    }

    if !blocked.is_empty() {
        return Err(format!(
            "Refusing coding_git_stage: path(s) require disabled git filter driver(s) ({}). Stage these files manually from your terminal so configured filters (such as Git LFS) run safely.",
            blocked.join(", ")
        ));
    }
    Ok(())
}

/// Strategy for establishing which history is already present at the push
/// destination during the outgoing Git LFS preflight check.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PushHistoryBase<'a> {
    /// Confirmed branch tip OID queried directly from the push destination
    /// (e.g. GitHub API `/git/ref/heads/<branch>`).
    ConfirmedTip(&'a str),
    /// The push destination is confirmed not to hold this branch (or could not
    /// be confirmed): scan the entire reachable history without subtracting any
    /// local tracking refs.
    EmptyDestination,
    /// Offline fallback (unit tests): subtract local `refs/remotes/<remote>/<branch>`
    /// ONLY when effective fetch and push destinations resolve to the exact same
    /// typed canonical repository.
    #[cfg(test)]
    LocalTrackingIfEquivalent,
}

/// Refuse `github_push_local` when outgoing commits on `HEAD` (towards
/// `push_remote` / optional `remote_branch`) require Git LFS object upload.
/// Because `github_push_local` intentionally disables git hooks (`--no-verify`
/// and `core.hooksPath=<NULL_DEVICE>`), `git-lfs pre-push` does not run and
/// pushing LFS pointer commits would leave missing LFS objects on the remote.
/// Evaluates `.gitattributes` strictly against each outgoing commit's committed
/// tree (never working-tree `.gitattributes` or local `.git/info/attributes`).
#[cfg(test)]
fn reject_outgoing_lfs_push(
    root: &Path,
    push_remote: &str,
    remote_branch: Option<&str>,
) -> Result<(), String> {
    reject_outgoing_lfs_push_for_commit_with_options(
        root,
        push_remote,
        remote_branch,
        "HEAD",
        PushHistoryBase::LocalTrackingIfEquivalent,
        None,
        None,
    )
    .map(|_| ())
}

/// Same as `reject_outgoing_lfs_push`, but inspects the exact resolved
/// `source_commit` OID that will be passed to `git push` against the confirmed
/// push-destination base so concurrent branch updates or stale fetch tracking
/// refs cannot slip an uninspected LFS commit between preflight and push.
///
/// Returns the destination tip the scan subtracted, if it subtracted one: the
/// push must then be leased to that exact tip (`--force-with-lease`), so a
/// destination moved back to an older commit after the scan cannot receive
/// commits the scan left out. The tip is checked to be an ancestor of
/// `source_commit`, so the leased update stays a fast-forward. `None` means
/// the whole reachable history was scanned and any destination state is
/// covered.
pub(crate) fn reject_outgoing_lfs_push_for_commit(
    root: &Path,
    push_remote: &str,
    remote_branch: Option<&str>,
    source_commit: &str,
    history_base: PushHistoryBase<'_>,
) -> Result<Option<String>, String> {
    reject_outgoing_lfs_push_for_commit_with_options(
        root,
        push_remote,
        remote_branch,
        source_commit,
        history_base,
        None,
        None,
    )
}

pub(crate) fn reject_outgoing_lfs_push_for_commit_with_options(
    root: &Path,
    push_remote: &str,
    remote_branch: Option<&str>,
    source_commit: &str,
    history_base: PushHistoryBase<'_>,
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<Option<String>, String> {
    let target_branch = match remote_branch {
        Some(name) if !name.is_empty() => Some(name.to_string()),
        _ => {
            // The full ref: a short name can be disambiguated (`heads/main`)
            // when a tag or another branch shares it.
            let branch_out =
                run_isolated_git_output(root, &str_git_args(["symbolic-ref", "--quiet", "HEAD"]))?;
            // A name that is not UTF-8 refuses: a lossy conversion could
            // name another branch's tracking ref.
            if branch_out.status.success() {
                std::str::from_utf8(&branch_out.stdout)
                    .map_err(|_| {
                        "Refusing git push: the current branch name is not valid UTF-8.".to_string()
                    })?
                    .trim_end_matches(['\r', '\n'])
                    .strip_prefix("refs/heads/")
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
            } else if branch_out.status.code() == Some(1) {
                None
            } else {
                return Err("Refusing git push: failed to read the current branch.".to_string());
            }
        }
    };

    let mut range_args: Vec<OsString> = vec![
        "log".into(),
        "--root".into(),
        "-m".into(),
        "--format=%x01%H".into(),
        "--raw".into(),
        "-z".into(),
        "--no-renames".into(),
        "--no-abbrev".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--no-show-signature".into(),
    ];

    let mut scanned_from: Option<String> = None;
    match history_base {
        PushHistoryBase::ConfirmedTip(tip_sha) => {
            let commit_spec = format!("{tip_sha}^{{commit}}");
            let verify = run_isolated_git_output(
                root,
                &[
                    OsString::from("rev-parse"),
                    OsString::from("--verify"),
                    OsString::from("--quiet"),
                    OsString::from(&commit_spec),
                ],
            )?;
            if verify.status.success() {
                let ancestor = run_isolated_git_output(
                    root,
                    &[
                        OsString::from("merge-base"),
                        OsString::from("--is-ancestor"),
                        OsString::from(&commit_spec),
                        OsString::from(format!("{source_commit}^{{commit}}")),
                    ],
                )?;
                match ancestor.status.code() {
                    Some(0) => {}
                    Some(1) => {
                        return Err(
                            "Refusing git push: the destination branch has commits that are not in your local branch. Pull or rebase first."
                                .to_string(),
                        )
                    }
                    _ => {
                        let stderr = String::from_utf8_lossy(&ancestor.stderr);
                        return Err(format!(
                            "Refusing git push: failed to compare the destination tip with the local branch ({}): {}",
                            exit_code(&ancestor.status),
                            sanitize_git_stderr(&stderr)
                        ));
                    }
                }
                range_args.push(OsString::from(format!("{tip_sha}..{source_commit}")));
                scanned_from = Some(tip_sha.to_string());
            } else {
                // Destination tip is not present locally -> scan all reachable commits.
                range_args.push(OsString::from(source_commit));
            }
        }
        PushHistoryBase::EmptyDestination => {
            range_args.push(OsString::from(source_commit));
        }
        #[cfg(test)]
        PushHistoryBase::LocalTrackingIfEquivalent => {
            let fetch_and_push_urls_match = remote_fetch_and_push_destinations_match(
                root,
                push_remote,
                global_config_override,
                system_config_override,
            )?;
            let mut used_tracking_ref = false;
            if fetch_and_push_urls_match {
                if let Some(ref branch_name) = target_branch {
                    let remote_ref = format!("refs/remotes/{push_remote}/{branch_name}");
                    let verify = run_isolated_git_output(
                        root,
                        &[
                            OsString::from("rev-parse"),
                            OsString::from("--verify"),
                            OsString::from("--quiet"),
                            OsString::from(&remote_ref),
                        ],
                    )?;
                    if verify.status.success() {
                        range_args.push(OsString::from(format!("{remote_ref}..{source_commit}")));
                        used_tracking_ref = true;
                    }
                }
            }
            if !used_tracking_ref {
                range_args.push(OsString::from(source_commit));
                if fetch_and_push_urls_match {
                    range_args.push("--not".into());
                    range_args.push(OsString::from(format!("--remotes={push_remote}")));
                }
            }
        }
    }
    let _ = (
        &target_branch,
        push_remote,
        global_config_override,
        system_config_override,
    );

    let log_out = run_isolated_git_output(root, &range_args)?;
    if !log_out.status.success() {
        let stderr = String::from_utf8_lossy(&log_out.stderr);
        return Err(format!(
            "Refusing git push: failed to inspect outgoing commits for Git LFS ({}): {}",
            exit_code(&log_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    let mut outgoing_oids: BTreeSet<String> = BTreeSet::new();
    let mut outgoing_paths_by_commit: BTreeMap<String, BTreeSet<Vec<u8>>> = BTreeMap::new();
    let mut current_commit: Option<String> = None;
    let mut raw_tokens = log_out.stdout.split(|&b| b == 0);
    while let Some(raw_token) = raw_tokens.next() {
        let trimmed = raw_token
            .iter()
            .position(|&b| b != b'\n' && b != b'\r')
            .map(|idx| &raw_token[idx..])
            .unwrap_or(&[]);
        if let Some(commit_bytes) = trimmed.strip_prefix(&[0x01]) {
            let oid = String::from_utf8_lossy(commit_bytes).trim().to_string();
            if !oid.is_empty() && oid.chars().all(|c| c.is_ascii_hexdigit()) {
                current_commit = Some(oid);
            }
            continue;
        }
        if !trimmed.starts_with(b":") {
            continue;
        }
        let Some(path_bytes) = raw_tokens.next() else {
            break;
        };
        let meta = String::from_utf8_lossy(&trimmed[1..]);
        let mut parts = meta.split_whitespace();
        let _old_mode = parts.next();
        let Some(new_mode) = parts.next() else {
            continue;
        };
        let _old_oid = parts.next();
        let Some(new_oid) = parts.next() else {
            continue;
        };
        if (new_mode == "100644" || new_mode == "100755")
            && !new_oid.is_empty()
            && !new_oid.bytes().all(|b| b == b'0')
        {
            outgoing_oids.insert(new_oid.to_string());
            if !path_bytes.is_empty() {
                if let Some(ref commit_oid) = current_commit {
                    outgoing_paths_by_commit
                        .entry(commit_oid.clone())
                        .or_default()
                        .insert(path_bytes.to_vec());
                }
            }
        }
    }

    if outgoing_oids.is_empty() {
        return Ok(scanned_from);
    }

    // 1. Check whether any outgoing path is marked `filter=lfs` strictly in the
    // committed `.gitattributes` tree of `commit_oid`. Evaluating committed blobs
    // directly ignores uncommitted working-tree `.gitattributes`, local
    // `.git/info/attributes`, and global `core.attributesFile`, and works
    // identically across all Git versions (including Git < 2.40).
    for (commit_oid, paths) in &outgoing_paths_by_commit {
        if paths.is_empty() {
            continue;
        }
        if committed_tree_paths_match_lfs_filter(root, commit_oid, paths)? {
            return Err(
                "Refusing git push: outgoing commit(s) touch Git LFS path(s), which is not supported while git hooks are disabled. Push manually from your terminal so Git LFS can upload its objects."
                    .to_string(),
            );
        }
    }

    // 2. Check the outgoing blobs Git LFS can read as pointers (under its
    // `blobSizeCutoff`) for Git LFS pointer headers.
    let mut oid_stdin = String::new();
    for oid in &outgoing_oids {
        oid_stdin.push_str(oid);
        oid_stdin.push('\n');
    }
    let check_out = run_isolated_git_output_with_stdin(
        root,
        &str_git_args([
            "cat-file",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ]),
        oid_stdin.as_bytes(),
    )?;
    if !check_out.status.success() {
        let stderr = String::from_utf8_lossy(&check_out.stderr);
        return Err(format!(
            "Refusing git push: failed to inspect outgoing blobs for Git LFS ({}): {}",
            exit_code(&check_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    let mut small_blobs = String::new();
    let metadata = std::str::from_utf8(&check_out.stdout).map_err(|_| INVALID_BLOB_BATCH)?;
    let mut lines = metadata.lines();
    for oid in &outgoing_oids {
        let header = lines.next().ok_or(INVALID_BLOB_BATCH)?;
        if checked_blob_size(header, oid)? < GIT_LFS_BLOB_SIZE_CUTOFF {
            small_blobs.push_str(oid);
            small_blobs.push('\n');
        }
    }
    if lines.next().is_some() {
        return Err(INVALID_BLOB_BATCH.into());
    }

    if small_blobs.is_empty() {
        return Ok(scanned_from);
    }

    let batch_out = run_isolated_git_output_with_stdin(
        root,
        &str_git_args(["cat-file", "--batch"]),
        small_blobs.as_bytes(),
    )?;
    if !batch_out.status.success() {
        let stderr = String::from_utf8_lossy(&batch_out.stderr);
        return Err(format!(
            "Refusing git push: failed to read outgoing blobs for Git LFS ({}): {}",
            exit_code(&batch_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    let mut raw = batch_out.stdout.as_slice();
    for oid in small_blobs.lines() {
        let content = take_batch_blob(&mut raw, oid)?;
        if is_git_lfs_pointer_bytes(content) {
            return Err(
                "Refusing git push: outgoing commit(s) contain Git LFS pointer blob(s), which require the git-lfs pre-push hook to upload objects. Push manually from your terminal so Git LFS can upload its objects."
                    .to_string(),
            );
        }
    }

    if !raw.is_empty() {
        return Err(INVALID_BLOB_BATCH.into());
    }
    Ok(scanned_from)
}

// cat-file can report missing objects on stdout and still exit successfully.
const INVALID_BLOB_BATCH: &str =
    "Refusing git push: incomplete or inconsistent Git LFS blob inspection";

fn checked_blob_size(header: &str, expected: &str) -> Result<usize, String> {
    let mut fields = header.split_whitespace();
    if fields.next() != Some(expected) || fields.next() != Some("blob") {
        return Err(INVALID_BLOB_BATCH.into());
    }
    let size = fields
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or(INVALID_BLOB_BATCH)?;
    if fields.next().is_some() {
        return Err(INVALID_BLOB_BATCH.into());
    }
    Ok(size)
}

fn take_batch_blob<'a>(input: &mut &'a [u8], expected: &str) -> Result<&'a [u8], String> {
    let nl = input
        .iter()
        .position(|b| *b == b'\n')
        .ok_or(INVALID_BLOB_BATCH)?;
    let header = std::str::from_utf8(&input[..nl]).map_err(|_| INVALID_BLOB_BATCH)?;
    let size = checked_blob_size(header, expected)?;
    let body = &input[nl + 1..];
    if body.get(size) != Some(&b'\n') {
        return Err(INVALID_BLOB_BATCH.into());
    }
    *input = &body[size + 1..];
    Ok(&body[..size])
}

// Each sentinel has the length of the token it replaces (`unset`,
// `unspecified`): the rewritten copy keeps every line's length and the file's
// size, so Git keeps or drops exactly the lines and the files it keeps or
// drops in the original (a line of 2048 bytes or more, a file of 100 MiB).
const SENTINEL_UNSET_FILTER: &str = "#uns#";
const SENTINEL_UNSPECIFIED_FILTER: &str = "#unspecif?#";

fn os_bytes_to_pathbuf(bytes: &[u8]) -> Result<PathBuf, String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        let s = std::str::from_utf8(bytes)
            .map_err(|_| "Non-UTF-8 git path is not representable on this platform".to_string())?;
        Ok(PathBuf::from(s))
    }
}

/// A `git` command in the scratch repository `dir`: no system or global
/// config, nothing from the caller's environment that redirects Git.
fn scratch_git_command(dir: &Path) -> Command {
    let mut cmd = crate::hidden_command("git");
    cmd.current_dir(dir);
    for var in STRIPPED_GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_PROTOCOL_FROM_USER", "0");
    cmd
}

/// The push URLs `git push <remote>` sends to, as Git computes them
/// (`remote.<name>.pushurl`, else `remote.<name>.url`, rewritten by
/// `url.<base>.insteadOf` and `url.<base>.pushInsteadOf`), for a remote
/// configured in any scope. `git remote get-url` answers only for a remote
/// configured in the repository, while `git push` also uses one from the
/// system or global config. Only the entries that decide the URLs are taken
/// from the effective config (read in the repository, its conditional
/// includes evaluated there): this remote's `url` and `pushurl`, and the
/// rewrite rules. They are written, escaped as Git reads them and in Git's
/// order, to the config file of a private scratch repository, where Git
/// resolves them; no value goes on a command line. One of them without a
/// value refuses, as Git dies on it.
pub(crate) fn effective_push_url_output(
    root: &Path,
    remote: &str,
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<std::process::Output, String> {
    let list = read_effective_config_list(
        root,
        SourceOverrides {
            global_config: global_config_override,
            system_config: system_config_override,
            ..SourceOverrides::default()
        },
    )?;
    let config = push_url_config(&list, remote)?;
    let scratch = init_scratch_repo()?;
    let config_file = scratch.path().join(".git").join("config");
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&config_file)
        .map_err(|e| format!("Failed to prepare the remote configuration: {e}"))?;
    std::io::Write::write_all(&mut file, &config)
        .map_err(|e| format!("Failed to prepare the remote configuration: {e}"))?;
    drop(file);
    let mut get_url = scratch_git_command(scratch.path());
    get_url
        .args(["remote", "get-url", "--push", "--all", "--"])
        .arg(remote);
    get_url.output().map_err(map_git_spawn_error)
}

/// The config text that decides `remote`'s push URLs: its `url` and
/// `pushurl`, and the `url.<base>.insteadOf` / `pushInsteadOf` rules, in the
/// order Git read them. Nothing else is copied: another remote's URL, which
/// can hold a credential, never leaves the repository's own config.
fn push_url_config(list: &ConfigList, remote: &str) -> Result<Vec<u8>, String> {
    let mut entries = Vec::new();
    for (key, value) in list {
        let Some((section, rest)) = key.split_once('.') else {
            continue;
        };
        let Some((subsection, variable)) = rest.rsplit_once('.') else {
            continue;
        };
        let section = section.to_ascii_lowercase();
        let variable = variable.to_ascii_lowercase();
        let wanted = match section.as_str() {
            "remote" => subsection == remote && matches!(variable.as_str(), "url" | "pushurl"),
            "url" => matches!(variable.as_str(), "insteadof" | "pushinsteadof"),
            _ => false,
        };
        if !wanted {
            continue;
        }
        let Some(value) = value else {
            return Err(
                "Refusing git push: a remote URL or URL rewrite key has no value.".to_string(),
            );
        };
        entries.push((section, subsection, variable, value.as_slice()));
    }
    push_url_config_text(&entries)
}

/// Config file text holding `entries` (section, subsection, variable, value)
/// in order, one section per entry, quoted and escaped as Git's config parser
/// reads them. A subsection or a value Git cannot hold (a newline in a
/// subsection, a NUL anywhere) refuses.
fn push_url_config_text(entries: &[(String, &str, String, &[u8])]) -> Result<Vec<u8>, String> {
    let invalid =
        || "Refusing git push: a remote URL or URL rewrite entry cannot be read.".to_string();
    let mut out = Vec::new();
    for (section, subsection, variable, value) in entries {
        if subsection.contains(['\n', '\0']) || value.contains(&0) {
            return Err(invalid());
        }
        out.extend_from_slice(b"\n[");
        out.extend_from_slice(section.as_bytes());
        out.extend_from_slice(b" \"");
        for b in subsection.bytes() {
            if b == b'"' || b == b'\\' {
                out.push(b'\\');
            }
            out.push(b);
        }
        out.extend_from_slice(b"\"]\n\t");
        out.extend_from_slice(variable.as_bytes());
        out.extend_from_slice(b" = \"");
        for &b in value.iter() {
            match b {
                b'"' => out.extend_from_slice(b"\\\""),
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\t' => out.extend_from_slice(b"\\t"),
                b'\x08' => out.extend_from_slice(b"\\b"),
                _ => out.push(b),
            }
        }
        out.extend_from_slice(b"\"\n");
    }
    Ok(out)
}

/// An empty scratch repository, deleted when the returned directory drops.
fn init_scratch_repo() -> Result<tempfile::TempDir, String> {
    let scratch = tempfile::tempdir()
        .map_err(|e| format!("Failed to create a temporary git workspace: {e}"))?;
    let init_out = scratch_git_command(scratch.path())
        .args(["init", "-q", "--template="])
        .output()
        .map_err(map_git_spawn_error)?;
    if !init_out.status.success() {
        let stderr = String::from_utf8_lossy(&init_out.stderr);
        return Err(format!(
            "Failed to initialize an isolated git workspace ({}): {}",
            exit_code(&init_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }
    Ok(scratch)
}

fn init_scratch_attr_repo(
    source_repo: &Path,
) -> Result<(tempfile::TempDir, Option<String>), String> {
    let scratch = init_scratch_repo()?;
    let ignore_case = read_git_config_value(source_repo, "core.ignoreCase", false, None);
    Ok((scratch, ignore_case))
}

fn validate_scratch_rel_path(scratch_root: &Path, rel_bytes: &[u8]) -> Result<PathBuf, String> {
    if rel_bytes.is_empty() || rel_bytes.starts_with(b"/") || rel_bytes.contains(&0) {
        return Err("Refusing invalid relative .gitattributes path".to_string());
    }
    let mut dest = scratch_root.to_path_buf();
    let mut segments = 0usize;
    for seg in rel_bytes.split(|&b| b == b'/') {
        if seg.is_empty() || seg == b"." || seg == b".." || seg.eq_ignore_ascii_case(b".git") {
            return Err("Refusing unsafe .gitattributes path segment".to_string());
        }
        #[cfg(windows)]
        {
            if seg.contains(&b'\\')
                || seg.contains(&b':')
                || seg.ends_with(b".")
                || seg.ends_with(b" ")
            {
                return Err("Refusing unsafe Windows .gitattributes path segment".to_string());
            }
        }
        dest.push(os_bytes_to_pathbuf(seg)?);
        segments += 1;
    }
    if segments == 0 {
        return Err("Refusing empty .gitattributes path".to_string());
    }
    Ok(dest)
}

fn write_scratch_rel_file(
    scratch_root: &Path,
    rel_bytes: &[u8],
    content: &[u8],
) -> Result<(), String> {
    let dest = validate_scratch_rel_path(scratch_root, rel_bytes)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to prepare isolated .gitattributes dir: {e}"))?;
    }
    std::fs::write(&dest, content)
        .map_err(|e| format!("Failed to write isolated .gitattributes file: {e}"))
}

fn run_command_with_stdin(
    cmd: &mut Command,
    stdin_bytes: &[u8],
    label: &str,
) -> Result<std::process::Output, String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(map_git_spawn_error)?;
    let stdin = child.stdin.take();
    std::thread::scope(|s| {
        let writer = stdin.map(|mut pipe| s.spawn(move || pipe.write_all(stdin_bytes)));
        let out = child.wait_with_output().map_err(map_git_spawn_error)?;
        if let Some(handle) = writer {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e))
                    if e.kind() == std::io::ErrorKind::BrokenPipe && !out.status.success() => {}
                Ok(Err(e)) => return Err(format!("Failed to write to {label} stdin: {e}")),
                Err(_) => return Err(format!("{label} stdin writer thread panicked")),
            }
        }
        Ok(out)
    })
}

/// Register index-backed `.gitattributes` blobs into the scratch repository's
/// index (same mode and stage) so scratch Git parses them with its native
/// buffer reader (`read_attr_from_buf`) and makes its own worktree-vs-index
/// choice.
fn write_scratch_index_entries(
    scratch_root: &Path,
    entries: &[(Vec<u8>, String, u8, Vec<u8>)],
) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut index_info = Vec::new();
    for (rel_bytes, mode, stage, content) in entries {
        let _ = validate_scratch_rel_path(scratch_root, rel_bytes)?;
        let mut hash_cmd = scratch_git_command(scratch_root);
        hash_cmd
            .arg("--no-pager")
            .args(["-c", "core.fsmonitor=false"])
            .args(["hash-object", "-w", "--no-filters", "--stdin"]);
        let hash_out = run_command_with_stdin(&mut hash_cmd, content, "git hash-object")?;
        if !hash_out.status.success() {
            return Err(
                "Refusing coding_git_stage: failed to store scratch index attributes".to_string(),
            );
        }
        let scratch_oid = std::str::from_utf8(&hash_out.stdout)
            .map_err(|_| "Refusing coding_git_stage: invalid scratch blob hash".to_string())?
            .trim();
        if scratch_oid.is_empty() || !scratch_oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Refusing coding_git_stage: invalid scratch blob hash".to_string());
        }
        let _ = write!(index_info, "{mode} {scratch_oid} {stage}\t");
        index_info.extend_from_slice(rel_bytes);
        index_info.push(0);
    }
    let mut upd_cmd = scratch_git_command(scratch_root);
    upd_cmd
        .arg("--no-pager")
        .args(["-c", "core.fsmonitor=false"])
        .args(["update-index", "-z", "--index-info"]);
    let upd_out = run_command_with_stdin(&mut upd_cmd, &index_info, "git update-index")?;
    if !upd_out.status.success() {
        return Err(
            "Refusing coding_git_stage: failed to populate scratch index attributes".to_string(),
        );
    }
    Ok(())
}

/// Git emits one NUL-delimited (path, attribute, value) triple per input.
type FilterValue<'a> = (&'a [u8], &'a [u8]);

fn checked_filter_values<P: AsRef<[u8]>>(
    output: &[u8],
    paths: impl IntoIterator<Item = P>,
) -> Result<Vec<FilterValue<'_>>, String> {
    let invalid = "Refusing incomplete or inconsistent git check-attr output";
    let mut fields = output.split(|b| *b == 0);
    let mut result = Vec::new();
    for expected in paths {
        let path = fields.next().ok_or(invalid)?;
        if path != expected.as_ref() || fields.next() != Some(b"filter".as_slice()) {
            return Err(invalid.into());
        }
        result.push((path, fields.next().ok_or(invalid)?));
    }
    if fields.next() != Some(&[][..]) || fields.next().is_some() {
        return Err(invalid.into());
    }
    Ok(result)
}

fn run_scratch_check_attr(
    scratch_root: &Path,
    ignore_case: Option<&str>,
    global_attr_file: Option<&Path>,
    stdin_paths: &[u8],
) -> Result<std::process::Output, String> {
    run_scratch_check_attr_inner(
        scratch_root,
        ignore_case,
        global_attr_file,
        true,
        false,
        stdin_paths,
    )
}

fn run_scratch_check_attr_inner(
    scratch_root: &Path,
    ignore_case: Option<&str>,
    global_attr_file: Option<&Path>,
    nosystem: bool,
    all_attrs: bool,
    stdin_paths: &[u8],
) -> Result<std::process::Output, String> {
    let mut cmd = crate::hidden_command("git");
    cmd.current_dir(scratch_root);
    for var in STRIPPED_GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GIT_SSH_COMMAND", "false")
        .env("GIT_EXTERNAL_DIFF", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_PROTOCOL_FROM_USER", "0");
    if nosystem {
        cmd.env("GIT_ATTR_NOSYSTEM", "1");
    } else {
        cmd.env_remove("GIT_ATTR_NOSYSTEM");
    }
    cmd.arg("--no-pager")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-c")
        .arg(format!("core.hooksPath={NULL_DEVICE}"))
        .arg("-c")
        .arg("protocol.allow=never");

    let mut attr_cfg = OsString::from("core.attributesFile=");
    if let Some(attr_path) = global_attr_file {
        attr_cfg.push(attr_path.as_os_str());
    }
    cmd.arg("-c").arg(attr_cfg);
    if let Some(ic) = ignore_case {
        cmd.arg("-c").arg(format!("core.ignoreCase={ic}"));
    }
    if all_attrs {
        cmd.args(["check-attr", "-a", "--stdin", "-z"]);
    } else {
        cmd.args(["check-attr", "--stdin", "-z", "filter"]);
    }
    run_command_with_stdin(&mut cmd, stdin_paths, "git check-attr")
}

/// Compare Git's native `check-attr -a` reading (system file enabled when
/// `native_nosystem` is false, plus `native_attr_file`) against the snapshot
/// (`GIT_ATTR_NOSYSTEM=1`, `snapshot_attr_file`). Used on Git before 2.42
/// where `git var GIT_ATTR_SYSTEM` is unavailable so any mis-resolved system
/// attributes path refuses fail-closed.
fn verify_system_attributes_oracle(
    scratch_root: &Path,
    ignore_case: Option<&str>,
    native_attr_file: Option<&Path>,
    native_nosystem: bool,
    snapshot_attr_file: Option<&Path>,
    stdin_paths: &[u8],
) -> Result<(), String> {
    let refused = || {
        "Refusing coding_git_stage: cannot establish where Git reads the system gitattributes. Stage from your terminal."
            .to_string()
    };
    let native_out = run_scratch_check_attr_inner(
        scratch_root,
        ignore_case,
        native_attr_file,
        native_nosystem,
        true,
        stdin_paths,
    )?;
    if !native_out.status.success() {
        return Err(refused());
    }
    let snapshot_out = run_scratch_check_attr_inner(
        scratch_root,
        ignore_case,
        snapshot_attr_file,
        true,
        true,
        stdin_paths,
    )?;
    if !snapshot_out.status.success() {
        return Err(refused());
    }
    if native_out.stdout != snapshot_out.stdout {
        return Err(refused());
    }
    Ok(())
}

/// Paths per `ls-tree` call when listing candidate attribute files.
const ATTR_CANDIDATES_PER_CALL: usize = 256;

/// The longest command line Windows lets a process start with (characters).
const WINDOWS_COMMAND_LINE_LIMIT: usize = 32_767;

/// Room kept for what the argument list does not show: the resolved program
/// path Windows writes first (up to `MAX_PATH` and quoting) and the
/// terminating NUL.
const COMMAND_LINE_PROGRAM_ALLOWANCE: usize = 1_024;

/// Characters one argument takes on a Windows command line at worst: the
/// surrounding quotes, the separating space, and a backslash before every
/// quote or backslash it holds.
fn windows_quoted_len(arg: &[u8]) -> usize {
    arg.len() + arg.iter().filter(|&&b| b == b'"' || b == b'\\').count() + 3
}

/// Characters left for candidate paths once `fixed` (the program and every
/// argument the call always carries: the isolation `-c` overrides, including
/// the ones mirrored from repository config, and the `ls-tree` arguments) is
/// on the command line.
fn attr_candidate_char_budget(fixed: &Command) -> usize {
    let used: usize = std::iter::once(fixed.get_program())
        .chain(fixed.get_args())
        .map(|arg| windows_quoted_len(arg.as_encoded_bytes()))
        .sum();
    WINDOWS_COMMAND_LINE_LIMIT.saturating_sub(COMMAND_LINE_PROGRAM_ALLOWANCE + used)
}

/// Split `candidates` into batches of at most `max_count` paths whose quoted
/// command-line length (`windows_quoted_len`) stays within `char_budget`. A
/// single path longer than the budget still gets a batch of its own: Git then
/// fails to start and the caller refuses.
fn attr_candidate_batches(
    candidates: &[Vec<u8>],
    max_count: usize,
    char_budget: usize,
) -> Vec<&[Vec<u8>]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut used = 0;
    for (index, candidate) in candidates.iter().enumerate() {
        let cost = windows_quoted_len(candidate);
        if index > start && (index - start >= max_count || used + cost > char_budget) {
            batches.push(&candidates[start..index]);
            start = index;
            used = 0;
        }
        used += cost;
    }
    if start < candidates.len() {
        batches.push(&candidates[start..]);
    }
    batches
}

/// The arguments every candidate `ls-tree` call carries before its paths.
fn ls_tree_attr_fixed_args(commit_oid: &str) -> Vec<OsString> {
    vec![
        OsString::from("--literal-pathspecs"),
        OsString::from("ls-tree"),
        OsString::from("--full-tree"),
        OsString::from("-z"),
        OsString::from(commit_oid),
        OsString::from("--"),
    ]
}

/// One `ls-tree` call: the candidates it lists and its full arguments.
type AttrLookupCall<'a> = (&'a [Vec<u8>], Vec<OsString>);

/// The `ls-tree` calls that list `candidates` in `commit_oid`: each batch of
/// candidates with its full argument list, the batches cut so every command
/// line stays within `WINDOWS_COMMAND_LINE_LIMIT` with the arguments the
/// isolated call always carries counted.
fn attr_lookup_calls<'a>(
    root: &Path,
    commit_oid: &str,
    candidates: &'a [Vec<u8>],
) -> Result<Vec<AttrLookupCall<'a>>, String> {
    let fixed_args = ls_tree_attr_fixed_args(commit_oid);
    let char_budget =
        attr_candidate_char_budget(&build_isolated_git_command(root, &fixed_args, &[])?);
    attr_candidate_batches(candidates, ATTR_CANDIDATES_PER_CALL, char_budget)
        .into_iter()
        .map(|chunk| {
            let mut args = fixed_args.clone();
            for candidate in chunk {
                args.push(os_bytes_to_pathbuf(candidate)?.into_os_string());
            }
            Ok((chunk, args))
        })
        .collect()
}

/// The committed `.gitattributes` blobs that can apply to `paths` in
/// `commit_oid`: the root one and the one in every ancestor directory of a
/// changed path. Only those entries are listed (`ls-tree` with literal,
/// top-level pathspecs), never the whole tree, so the cost follows the depth
/// of the changed paths and not the size of the repository.
fn committed_attribute_entries(
    root: &Path,
    commit_oid: &str,
    paths: &BTreeSet<Vec<u8>>,
) -> Result<Vec<(Vec<u8>, String)>, String> {
    let mut candidates: BTreeSet<Vec<u8>> = BTreeSet::new();
    for path in paths {
        candidates.insert(b".gitattributes".to_vec());
        let mut end = 0;
        while let Some(pos) = path[end..].iter().position(|&b| b == b'/') {
            end += pos;
            let mut candidate = path[..end].to_vec();
            candidate.extend_from_slice(b"/.gitattributes");
            candidates.insert(candidate);
            end += 1;
        }
    }

    let candidates: Vec<Vec<u8>> = candidates.into_iter().collect();
    let mut attr_entries: Vec<(Vec<u8>, String)> = Vec::new();
    for (chunk, args) in attr_lookup_calls(root, commit_oid, &candidates)? {
        let tree_out = run_isolated_git_output(root, &args)?;
        if !tree_out.status.success() {
            let stderr = String::from_utf8_lossy(&tree_out.stderr);
            return Err(format!(
                "Refusing git push: failed to inspect committed tree for Git LFS ({}): {}",
                exit_code(&tree_out.status),
                sanitize_git_stderr(&stderr)
            ));
        }
        for entry in tree_out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            let Some(tab_pos) = entry.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let path_bytes = &entry[tab_pos + 1..];
            if !chunk
                .iter()
                .any(|candidate| candidate.as_slice() == path_bytes)
            {
                continue;
            }
            let meta = String::from_utf8_lossy(&entry[..tab_pos]);
            let mut parts = meta.split_whitespace();
            let mode = parts.next();
            let Some(kind) = parts.next() else {
                continue;
            };
            let Some(oid) = parts.next() else {
                continue;
            };
            if matches!(mode, Some("100644" | "100755")) && kind == "blob" && !oid.is_empty() {
                attr_entries.push((path_bytes.to_vec(), oid.to_string()));
            }
        }
    }
    Ok(attr_entries)
}

/// Evaluate committed `.gitattributes` blobs inside `commit_oid` for the exact
/// `paths` modified by that commit using native `git check-attr` inside an
/// isolated temporary repository. This preserves 100% of Git's native attribute
/// semantics (macros, `-macro`, POSIX classes, `core.ignoreCase`, C-style
/// quoting, raw non-UTF-8 paths) while strictly excluding working-tree
/// `.gitattributes`, local `.git/info/attributes`, and global
/// `core.attributesFile` across all Git versions (including Git < 2.40).
fn committed_tree_paths_match_lfs_filter(
    root: &Path,
    commit_oid: &str,
    paths: &BTreeSet<Vec<u8>>,
) -> Result<bool, String> {
    let attr_entries = committed_attribute_entries(root, commit_oid, paths)?;
    if attr_entries.is_empty() {
        return Ok(false);
    }

    let mut attr_oids = String::new();
    for (_, oid) in &attr_entries {
        attr_oids.push_str(oid);
        attr_oids.push('\n');
    }

    let batch_out = run_isolated_git_output_with_stdin(
        root,
        &str_git_args(["cat-file", "--batch"]),
        attr_oids.as_bytes(),
    )?;
    if !batch_out.status.success() {
        let stderr = String::from_utf8_lossy(&batch_out.stderr);
        return Err(format!(
            "Refusing git push: failed to read committed .gitattributes blobs ({}): {}",
            exit_code(&batch_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    let (scratch, ignore_case) = init_scratch_attr_repo(root)?;
    let mut raw = batch_out.stdout.as_slice();
    for (rel_path_bytes, oid) in &attr_entries {
        let content = take_batch_blob(&mut raw, oid)?;
        write_scratch_rel_file(scratch.path(), rel_path_bytes, content)?;
    }
    if !raw.is_empty() {
        return Err(INVALID_BLOB_BATCH.into());
    }

    let mut attr_stdin = Vec::new();
    for path in paths {
        attr_stdin.extend_from_slice(path);
        attr_stdin.push(0);
    }

    let attr_out =
        run_scratch_check_attr(scratch.path(), ignore_case.as_deref(), None, &attr_stdin)?;
    if !attr_out.status.success() {
        let stderr = String::from_utf8_lossy(&attr_out.stderr);
        return Err(format!(
            "Refusing git push: failed to evaluate committed gitattributes ({}): {}",
            exit_code(&attr_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    Ok(checked_filter_values(&attr_out.stdout, paths)?
        .iter()
        .any(|(_, value)| *value == b"lfs"))
}

/// How Git parses an attributes source: files on disk (`read_attr_from_file`)
/// strip one leading UTF-8 BOM and CR before LF; index or tree blobs
/// (`read_attr_from_buf`) keep both as part of the first line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AttrReader {
    File,
    Buffer,
}

/// Rewrite literal `filter=unset` and `filter=unspecified` tokens in an
/// attributes file into unambiguous sentinel driver names while leaving
/// `-filter`, `!filter`, patterns, quotes, and macro definitions intact so
/// native `git check-attr` can distinguish driver selection from exemptions.
///
/// Each token is replaced byte for byte by a sentinel of the same length, so
/// every line keeps its length and the file its size: a line or a file Git
/// ignores in the original is ignored in the copy, and nothing it reads is
/// lost or added. A source that already holds a sentinel name refuses (its
/// answer could not be told apart), and so does one with a NUL byte: Git reads
/// such a line only up to the NUL, so a token the NUL cuts short would be
/// read by Git and missed here.
fn rewrite_ambiguous_filter_tokens(raw: &[u8], reader: AttrReader) -> Result<Vec<u8>, String> {
    if raw.contains(&0) {
        return Err(
            "Refusing coding_git_stage: an attributes file contains a NUL byte, which Git reads up to the NUL. Stage from your terminal."
                .to_string(),
        );
    }
    for sentinel in [SENTINEL_UNSET_FILTER, SENTINEL_UNSPECIFIED_FILTER] {
        if raw
            .windows(sentinel.len())
            .any(|window| window == sentinel.as_bytes())
        {
            return Err(format!(
                "Refusing coding_git_stage: an attributes file holds '{sentinel}', reserved for this check. Stage from your terminal."
            ));
        }
    }
    let mut out = Vec::with_capacity(raw.len());
    // Git's file reader skips one UTF-8 byte order mark at the start of the
    // file; its buffer reader (index/tree blobs) does not.
    let raw = if reader == AttrReader::File {
        match raw.strip_prefix(UTF8_BOM) {
            Some(rest) => {
                out.extend_from_slice(UTF8_BOM);
                rest
            }
            None => raw,
        }
    } else {
        raw
    };
    for line in raw.split_inclusive(|&b| b == b'\n') {
        let (body, line_end) = if reader == AttrReader::File {
            if let Some(stripped) = line.strip_suffix(b"\r\n") {
                (stripped, &b"\r\n"[..])
            } else if let Some(stripped) = line.strip_suffix(b"\n") {
                (stripped, &b"\n"[..])
            } else {
                (line, &b""[..])
            }
        } else if let Some(stripped) = line.strip_suffix(b"\n") {
            (stripped, &b"\n"[..])
        } else {
            (line, &b""[..])
        };

        // Git's `parse_attr_line`: blanks are only ` \t\r\n`; a pattern
        // starting with `"` is C-unquoted when that succeeds, else (an
        // unclosed quote, an unknown escape) it is read literally up to the
        // first blank like any other; states end at a blank.
        let first = body
            .iter()
            .position(|&b| !is_attr_blank(b))
            .unwrap_or(body.len());
        if first >= body.len() || body[first] == b'#' {
            out.extend_from_slice(line);
            continue;
        }
        let pattern_end = (body[first] == b'"')
            .then(|| c_quoted_len(&body[first..]))
            .flatten()
            .map(|len| first + len)
            .unwrap_or_else(|| {
                body[first..]
                    .iter()
                    .position(|&b| is_attr_blank(b))
                    .map_or(body.len(), |len| first + len)
            });

        let mut joined = body[..pattern_end].to_vec();
        let mut rest = &body[pattern_end..];
        while !rest.is_empty() {
            if is_attr_blank(rest[0]) {
                let ws_end = rest
                    .iter()
                    .position(|&b| !is_attr_blank(b))
                    .unwrap_or(rest.len());
                joined.extend_from_slice(&rest[..ws_end]);
                rest = &rest[ws_end..];
            } else {
                let tok_end = rest
                    .iter()
                    .position(|&b| is_attr_blank(b))
                    .unwrap_or(rest.len());
                let tok = &rest[..tok_end];
                if tok == b"filter=unset" {
                    joined.extend_from_slice(b"filter=");
                    joined.extend_from_slice(SENTINEL_UNSET_FILTER.as_bytes());
                } else if tok == b"filter=unspecified" {
                    joined.extend_from_slice(b"filter=");
                    joined.extend_from_slice(SENTINEL_UNSPECIFIED_FILTER.as_bytes());
                } else {
                    joined.extend_from_slice(tok);
                }
                rest = &rest[tok_end..];
            }
        }

        debug_assert_eq!(joined.len(), body.len());
        out.extend_from_slice(&joined);
        out.extend_from_slice(line_end);
    }
    Ok(out)
}

/// A blank in an attributes line, as Git's `attr.c` defines it.
fn is_attr_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

/// The length of a C-quoted string at the start of `s` (opening and closing
/// quotes included) when Git's `unquote_c_style` accepts it: the escapes
/// `\a \b \f \n \r \t \v \\ \"` and three octal digits starting `0`-`3`.
/// `None` for an unclosed quote or any other escape, which Git then reads as
/// an unquoted pattern.
fn c_quoted_len(s: &[u8]) -> Option<usize> {
    let mut i = 1;
    loop {
        match *s.get(i)? {
            b'"' => return Some(i + 1),
            b'\\' => match *s.get(i + 1)? {
                b'a' | b'b' | b'f' | b'n' | b'r' | b't' | b'v' | b'\\' | b'"' => i += 2,
                b'0'..=b'3' => {
                    let octal = |k: usize| matches!(s.get(k), Some(b'0'..=b'7'));
                    if !(octal(i + 2) && octal(i + 3)) {
                        return None;
                    }
                    i += 4;
                }
                _ => return None,
            },
            _ => i += 1,
        }
    }
}

/// Mirror the repository's `.gitattributes` layers (working-tree files into
/// the scratch working tree, index blobs into the scratch index with their
/// original mode and stage, and common-dir `info/attributes`) so scratch Git
/// makes its own worktree-vs-index choice and applies its native file or
/// buffer reader to each layer. When `rewrite` is true, ambiguous `filter=`
/// tokens are rewritten using each layer's reader semantics.
fn mirror_repo_attributes_to_scratch(
    workspace_root: &Path,
    index_file: Option<&Path>,
    rewrite: bool,
) -> Result<(tempfile::TempDir, Option<String>), String> {
    let (scratch, ignore_case) = init_scratch_attr_repo(workspace_root)?;
    let env_storage: Vec<(&str, &OsStr)> = index_file
        .map(|p| vec![("GIT_INDEX_FILE", p.as_os_str())])
        .unwrap_or_default();

    // (a) Working-tree `.gitattributes` (WITHOUT `--exclude-standard` so
    // ignored working-tree `.gitattributes` are seen).
    let ls_out = run_isolated_git_output_with_env_and_extra_config(
        workspace_root,
        &literal_git_args(["ls-files", "--cached", "--others", "--full-name", "-z"]),
        &env_storage,
        &[],
    )?;
    if !ls_out.status.success() {
        let stderr = String::from_utf8_lossy(&ls_out.stderr);
        return Err(format!(
            "Refusing coding_git_stage: failed to enumerate .gitattributes for filter disambiguation ({}): {}",
            exit_code(&ls_out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    let mut attr_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    for entry in ls_out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        if entry == b".gitattributes" || entry.ends_with(b"/.gitattributes") {
            attr_paths.insert(entry.to_vec());
        }
    }

    for rel_bytes in &attr_paths {
        let mut wt_path = workspace_root.to_path_buf();
        for seg in rel_bytes.split(|&b| b == b'/') {
            wt_path.push(os_bytes_to_pathbuf(seg)?);
        }
        match std::fs::symlink_metadata(&wt_path) {
            Ok(meta) if meta.file_type().is_file() => {
                // Git skips a working-tree `.gitattributes` at or above
                // `GIT_ATTR_MAX_FILE_SIZE` and falls back to the index blob.
                if meta.len() >= GIT_ATTR_MAX_FILE_SIZE {
                    continue;
                }
                let content = std::fs::read(&wt_path).map_err(|e| {
                    format!("Refusing coding_git_stage: cannot read .gitattributes: {e}")
                })?;
                let bytes = if rewrite {
                    rewrite_ambiguous_filter_tokens(&content, AttrReader::File)?
                } else {
                    content
                };
                write_scratch_rel_file(scratch.path(), rel_bytes, &bytes)?;
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "Refusing coding_git_stage: cannot inspect .gitattributes: {e}"
                ));
            }
            // Absent or non-regular (symlink, directory): Git ignores it and
            // falls back to the index entry mirrored below.
            Ok(_) | Err(_) => {}
        }
    }

    // (b) Index `.gitattributes` entries (all stages, read by OID so index
    // blobs stay in the scratch index and keep `read_attr_from_buf` semantics).
    let index_entries = read_index_entries(workspace_root, index_file)?;
    let mut index_attr_entries: Vec<(Vec<u8>, String, String, u8)> = Vec::new();
    let mut unique_oids: BTreeSet<String> = BTreeSet::new();
    for (rel_bytes, entries) in index_entries {
        if rel_bytes != b".gitattributes" && !rel_bytes.ends_with(b"/.gitattributes") {
            continue;
        }
        for entry in entries {
            if !entry.intent_to_add && matches!(entry.mode.as_str(), "100644" | "100755") {
                unique_oids.insert(entry.oid.clone());
                index_attr_entries.push((rel_bytes.clone(), entry.mode, entry.oid, entry.stage));
            }
        }
    }

    if !index_attr_entries.is_empty() {
        let oid_list: Vec<String> = unique_oids.into_iter().collect();
        let mut check_stdin = String::new();
        for oid in &oid_list {
            check_stdin.push_str(oid);
            check_stdin.push('\n');
        }
        let check_out = run_isolated_git_output_with_stdin(
            workspace_root,
            &str_git_args(["cat-file", "--batch-check"]),
            check_stdin.as_bytes(),
        )?;
        if !check_out.status.success() {
            return Err("Refusing coding_git_stage: cannot inspect index attributes".into());
        }
        let mut readable_oids: Vec<String> = Vec::new();
        let check_lines: Vec<&str> = std::str::from_utf8(&check_out.stdout)
            .map_err(|_| "Refusing coding_git_stage: cannot inspect index attributes".to_string())?
            .lines()
            .collect();
        if check_lines.len() != oid_list.len() {
            return Err("Refusing coding_git_stage: cannot inspect index attributes".into());
        }
        for (line, oid) in check_lines.iter().zip(&oid_list) {
            let size = checked_blob_size(line, oid)?;
            if (size as u64) < GIT_ATTR_MAX_FILE_SIZE {
                readable_oids.push(oid.clone());
            }
        }
        let mut blob_by_oid: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        if !readable_oids.is_empty() {
            let mut batch_stdin = String::new();
            for oid in &readable_oids {
                batch_stdin.push_str(oid);
                batch_stdin.push('\n');
            }
            let batch_out = run_isolated_git_output_with_stdin(
                workspace_root,
                &str_git_args(["cat-file", "--batch"]),
                batch_stdin.as_bytes(),
            )?;
            if !batch_out.status.success() {
                return Err("Refusing coding_git_stage: cannot verify index attributes".into());
            }
            let mut raw = batch_out.stdout.as_slice();
            for oid in &readable_oids {
                let content = take_batch_blob(&mut raw, oid)?;
                let bytes = if rewrite {
                    rewrite_ambiguous_filter_tokens(content, AttrReader::Buffer)?
                } else {
                    content.to_vec()
                };
                blob_by_oid.insert(oid.clone(), bytes);
            }
            if !raw.is_empty() {
                return Err(INVALID_BLOB_BATCH.into());
            }
        }
        let mut scratch_entries = Vec::new();
        for (rel_bytes, mode, oid, stage) in index_attr_entries {
            if let Some(bytes) = blob_by_oid.get(&oid) {
                scratch_entries.push((rel_bytes, mode, stage, bytes.clone()));
            }
        }
        write_scratch_index_entries(scratch.path(), &scratch_entries)?;
    }

    // (c) Common-dir `info/attributes` (supports normal repos and linked worktrees).
    let common_dir_raw = run_git_stdout(
        workspace_root,
        &str_git_args(["rev-parse", "--git-common-dir"]),
    )?;
    let common_dir_trimmed = common_dir_raw.trim_end_matches(&['\r', '\n'][..]);
    let common_dir_path = PathBuf::from(common_dir_trimmed);
    let resolved_common_dir = if common_dir_path.is_absolute() {
        common_dir_path
    } else {
        workspace_root.join(common_dir_path)
    };
    let info_attr_path = resolved_common_dir.join("info").join("attributes");
    match std::fs::symlink_metadata(&info_attr_path) {
        Ok(meta) if meta.file_type().is_file() => {
            if meta.len() < GIT_ATTR_MAX_FILE_SIZE {
                let content = std::fs::read(&info_attr_path).map_err(|e| {
                    format!("Refusing coding_git_stage: cannot read info/attributes: {e}")
                })?;
                let bytes = if rewrite {
                    rewrite_ambiguous_filter_tokens(&content, AttrReader::File)?
                } else {
                    content
                };
                let dst_info_dir = scratch.path().join(".git").join("info");
                std::fs::create_dir_all(&dst_info_dir).map_err(|e| {
                    format!("Refusing coding_git_stage: failed to prepare scratch info dir: {e}")
                })?;
                std::fs::write(dst_info_dir.join("attributes"), bytes).map_err(|e| {
                    format!(
                        "Refusing coding_git_stage: failed to write scratch info/attributes: {e}"
                    )
                })?;
            }
        }
        Ok(_) => return Err("Refusing coding_git_stage: non-regular info/attributes".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "Refusing coding_git_stage: cannot inspect info/attributes: {e}"
            ));
        }
    }

    Ok((scratch, ignore_case))
}

/// Disambiguate `filter=unset` vs `-filter` and `filter=unspecified` vs
/// `!filter`/unspecified using native `git check-attr` in an isolated scratch
/// repository. Faithfully honors Git's symlink non-traversal, index fallback
/// with native buffer semantics when a tracked `.gitattributes` is
/// absent/symlinked/oversized, untracked ignored `.gitattributes`, common-dir
/// `info/attributes` (for linked worktrees), and `core.ignoreCase`. Fails
/// closed on any unreadable or indeterminate source.
fn disambiguate_ambiguous_filter_attrs_native(
    workspace_root: &Path,
    ambiguous_paths: &[(&[u8], &[u8])],
    outside_attr_file: Option<&Path>,
    index_file: Option<&Path>,
) -> Result<Vec<String>, String> {
    let (scratch, ignore_case) =
        mirror_repo_attributes_to_scratch(workspace_root, index_file, true)?;

    // 1. Attributes outside the repository (the caller's snapshot of the
    // system file and the effective `core.attributesFile`), if any.
    let scratch_global_attr = if let Some(outside_path) = outside_attr_file {
        let meta = std::fs::symlink_metadata(outside_path).map_err(|e| {
            format!(
                "Refusing coding_git_stage: cannot inspect the outside attributes snapshot: {e}"
            )
        })?;
        if meta.file_type().is_file() {
            let content = std::fs::read(outside_path).map_err(|e| {
                format!(
                    "Refusing coding_git_stage: cannot read the outside attributes snapshot: {e}"
                )
            })?;
            let rewritten = rewrite_ambiguous_filter_tokens(&content, AttrReader::File)?;
            let dst = scratch.path().join(".git").join("aero-global-attributes");
            std::fs::write(&dst, rewritten).map_err(|e| {
                format!(
                    "Refusing coding_git_stage: failed to stage isolated global attributes: {e}"
                )
            })?;
            Some(dst)
        } else {
            return Err(
                "Refusing coding_git_stage: the outside attributes snapshot is not a regular file"
                    .into(),
            );
        }
    } else {
        None
    };

    let mut stdin_buf = Vec::new();
    for (p, _) in ambiguous_paths {
        stdin_buf.extend_from_slice(p);
        stdin_buf.push(0);
    }

    let out = run_scratch_check_attr(
        scratch.path(),
        ignore_case.as_deref(),
        scratch_global_attr.as_deref(),
        &stdin_buf,
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Refusing coding_git_stage: failed to disambiguate filter attributes ({}): {}",
            exit_code(&out.status),
            sanitize_git_stderr(&stderr)
        ));
    }

    let mut blocked = Vec::new();
    let values = checked_filter_values(&out.stdout, ambiguous_paths.iter().map(|(p, _)| p))?;
    for ((path_bytes, value_bytes), (_, original)) in values.into_iter().zip(ambiguous_paths) {
        if matches!(value_bytes, b"unset" | b"unspecified") {
            if value_bytes != *original {
                return Err(
                    "Refusing coding_git_stage: inconsistent filter attribute state".into(),
                );
            }
            continue;
        }
        let path_str = String::from_utf8_lossy(path_bytes);
        if value_bytes == SENTINEL_UNSET_FILTER.as_bytes() {
            blocked.push(format!("{path_str} (filter=unset)"));
        } else if value_bytes == SENTINEL_UNSPECIFIED_FILTER.as_bytes() {
            blocked.push(format!("{path_str} (filter=unspecified)"));
        } else {
            let filter_str = String::from_utf8_lossy(value_bytes);
            blocked.push(format!("{path_str} (filter={filter_str})"));
        }
    }
    Ok(blocked)
}

/// Where Git reads the system-wide gitattributes file, whether or not it
/// exists, plus whether the pre-2.42 fallback was used. Git 2.42 and later
/// report it (`git var GIT_ATTR_SYSTEM`, with `GIT_ATTR_NOSYSTEM` unset). An
/// older Git cannot, so the fallback reads the lexical system config path via
/// `git config --system --list --show-origin --null` first (which does not
/// resolve symlinks), falling back to `--edit` when the system config is empty
/// or missing, and staging verifies the result against Git's own reading in a
/// scratch repo. Neither answering refuses: the check cannot know which
/// filters the system file selects.
fn resolve_system_attributes_location(root: &Path) -> Result<(Option<PathBuf>, bool), String> {
    // Git reads no system file when the user's environment says so.
    if system_attributes_disabled(std::env::var_os("GIT_ATTR_NOSYSTEM"))? {
        return Ok((None, false));
    }
    // The location is fixed for the Git installation: asked once per run.
    static LOCATION: std::sync::OnceLock<(Option<PathBuf>, bool)> = std::sync::OnceLock::new();
    if let Some(location) = LOCATION.get() {
        return Ok(location.clone());
    }
    let location = query_system_attributes_location(root)?;
    Ok(LOCATION.get_or_init(|| location).clone())
}

/// Whether a `GIT_ATTR_NOSYSTEM` value turns the system attributes file off,
/// read as Git reads it (`git_env_bool`): a value that is not a boolean makes
/// Git die, so it refuses.
fn system_attributes_disabled(value: Option<OsString>) -> Result<bool, String> {
    let Some(value) = value else {
        return Ok(false);
    };
    value.to_str().and_then(parse_git_bool).ok_or_else(|| {
        "Refusing the Git operation: GIT_ATTR_NOSYSTEM is not a boolean.".to_string()
    })
}

/// `resolve_system_attributes_location` without the cache.
fn query_system_attributes_location(root: &Path) -> Result<(Option<PathBuf>, bool), String> {
    let mut var = base_isolated_git_command(root);
    var.env_remove("GIT_ATTR_NOSYSTEM")
        .args(["var", "GIT_ATTR_SYSTEM"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(location) = reported_git_path(var.output().map_err(map_git_spawn_error)?) {
        return Ok((location, false));
    }
    Ok((
        system_attributes_beside_system_config_with(root, None)?,
        true,
    ))
}

/// The output of a Git query that prints one path: `None` when it failed,
/// `Some(None)` for an empty answer.
fn reported_git_path(out: std::process::Output) -> Option<Option<PathBuf>> {
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim_end_matches(['\n', '\r']);
    Some((!text.is_empty()).then(|| PathBuf::from(text)))
}

/// The `gitattributes` file beside the system config Git reports (see
/// `resolve_system_attributes_location`).
#[cfg(test)]
fn system_attributes_beside_system_config(root: &Path) -> Result<Option<PathBuf>, String> {
    system_attributes_beside_system_config_with(root, None)
}

/// Lookup helper for the pre-2.42 fallback. `system_config_env` is `None` in
/// production (which removes `GIT_CONFIG_SYSTEM` so Git reports its built-in
/// installation path) and `Some(path)` in tests covering symlinked configs.
fn system_attributes_beside_system_config_with(
    root: &Path,
    system_config_env: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    // 1. Primary: `--show-origin --null` without `--includes` prints the
    // lexical `system_path(ETC_GITCONFIG)` (preserving symlink parents) as
    // `file:<path>\0...` whenever the system config has at least one entry.
    let mut list = base_isolated_git_command(root);
    list.env_remove("GIT_CONFIG_NOSYSTEM");
    match system_config_env {
        Some(path) => {
            list.env("GIT_CONFIG_SYSTEM", path);
        }
        None => {
            list.env_remove("GIT_CONFIG_SYSTEM");
        }
    }
    list.args(["config", "--system", "--list", "--show-origin", "--null"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let list_out = list.output().map_err(map_git_spawn_error)?;
    if list_out.status.success() {
        if let Some(first_origin) = list_out.stdout.split(|&b| b == 0).next() {
            if let Some(path_bytes) = first_origin.strip_prefix(b"file:") {
                if !path_bytes.is_empty() {
                    let system_config = os_bytes_to_pathbuf(path_bytes)?;
                    return Ok(system_config.parent().map(|dir| dir.join("gitattributes")));
                }
            }
        }
    }

    // 2. When the system config is empty or missing (the Debian/Ubuntu
    // default), ask `--edit` for the built-in path; staging then verifies the
    // chosen location with `verify_system_attributes_oracle`.
    let mut edit = base_isolated_git_command(root);
    // The editor holds shell quoting, so Git runs it through its shell on
    // every platform (Git for Windows' `sh` included): `printf` is a builtin.
    edit.env_remove("GIT_CONFIG_NOSYSTEM");
    match system_config_env {
        Some(path) => {
            edit.env("GIT_CONFIG_SYSTEM", path);
        }
        None => {
            edit.env_remove("GIT_CONFIG_SYSTEM");
        }
    }
    edit.env("GIT_EDITOR", "printf '%s\\n'")
        .args(["config", "--system", "--edit"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match reported_git_path(edit.output().map_err(map_git_spawn_error)?) {
        Some(Some(system_config)) => Ok(system_config
            .parent()
            .map(|dir| dir.join("gitattributes"))),
        _ => Err(
            "Refusing the Git operation: Git did not report where its system gitattributes file is."
                .to_string(),
        ),
    }
}

/// The attributes file Git reads besides the repository's own: the effective
/// `core.attributesFile` (system, global and repository scopes in Git's order,
/// so a repository setting overrides the global one), turned off by an empty
/// value, or the XDG default when no scope sets it or the last value is an
/// `:(optional)` path that does not exist.
fn resolve_effective_attributes_file(
    root: &Path,
    list: &ConfigList,
    overrides: SourceOverrides<'_>,
) -> Result<Option<PathBuf>, String> {
    match resolve_path_config(root, list, "core.attributesFile")? {
        Some(raw_bytes) if raw_bytes.is_empty() => return Ok(None),
        Some(raw_bytes) => {
            let p = os_bytes_to_pathbuf(&raw_bytes)?;
            let resolved = if p.is_absolute() { p } else { root.join(p) };
            if resolved.is_file() {
                return Ok(Some(resolved));
            }
            return Ok(None);
        }
        None => {}
    }
    if overrides.global_config.is_some() || overrides.system_config.is_some() {
        return Ok(None);
    }
    let default_path =
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(xdg).join("git").join("attributes")
        } else if let Some(home) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|v| !v.is_empty())
        {
            PathBuf::from(home)
                .join(".config")
                .join("git")
                .join("attributes")
        } else {
            return Ok(None);
        };
    if default_path.is_file() {
        Ok(Some(default_path))
    } else {
        Ok(None)
    }
}

/// Whether a filter driver named `driver` is configured in the effective
/// config (system, global and repository scopes in Git's order, last value
/// wins), so a driver literally named `unset` or `unspecified` defined only in
/// the system config is still told apart from an unset attribute. A command
/// key counts when it is non-empty; `required` is read as Git reads it, a
/// boolean, so a bare `required` key (no `=`) counts as `true`.
fn has_configured_filter_driver(
    root: &Path,
    driver: &str,
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<bool, String> {
    for suffix in ["clean", "smudge", "process"] {
        let key = format!("filter.{driver}.{suffix}");
        if read_effective_git_config_entry(
            root,
            &key,
            None,
            global_config_override,
            system_config_override,
        )?
        .is_some_and(|value| !value.is_empty())
        {
            return Ok(true);
        }
    }
    let required = read_effective_git_config_entry(
        root,
        &format!("filter.{driver}.required"),
        Some("bool"),
        global_config_override,
        system_config_override,
    )?;
    Ok(required.is_some_and(|value| value.trim_ascii() == b"true"))
}

/// Typed canonical repository destination used to compare whether fetch and
/// push URLs target the exact same repository without conflating local
/// filesystem paths or stripping `.git` from non-GitHub paths.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CanonicalGitDestination {
    GitHub { owner: String, repo: String },
    Exact(String),
}

#[cfg(test)]
impl CanonicalGitDestination {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }

        // 1. Standard URL schemes (`https://`, `http://`, `ssh://`): split
        // authority from path FIRST so `@` in a path cannot spoof authority.
        let lower = trimmed.to_ascii_lowercase();
        let scheme_and_rest = if let Some(rest) = lower.strip_prefix("https://") {
            Some(("https", rest))
        } else if let Some(rest) = lower.strip_prefix("http://") {
            Some(("http", rest))
        } else {
            lower.strip_prefix("ssh://").map(|rest| ("ssh", rest))
        };

        if let Some((scheme, rest)) = scheme_and_rest {
            if let Some((authority, path)) = rest.split_once('/') {
                let host = authority
                    .rsplit_once('@')
                    .map(|(_, h)| h)
                    .unwrap_or(authority);
                let host_matches = match scheme {
                    "https" => host == "github.com" || host == "github.com:443",
                    "http" => host == "github.com" || host == "github.com:80",
                    "ssh" => host == "github.com" || host == "github.com:22",
                    _ => false,
                };
                if host_matches {
                    if let Some((owner, repo)) = parse_github_owner_repo_path(path) {
                        return Some(Self::GitHub { owner, repo });
                    }
                }
            }
            return Some(Self::Exact(trimmed.trim_end_matches('/').to_string()));
        }

        // 2. SCP-style `git@github.com:owner/repo[.git]`.
        if let Some(path) = lower.strip_prefix("git@github.com:") {
            if let Some((owner, repo)) = parse_github_owner_repo_path(path) {
                return Some(Self::GitHub { owner, repo });
            }
        }

        // 3. All other URLs / local filesystem paths keep their exact path
        // (preserving `.git` distinctions between `/tmp/repo` and `/tmp/repo.git`).
        Some(Self::Exact(trimmed.trim_end_matches('/').to_string()))
    }
}

#[cfg(test)]
fn parse_github_owner_repo_path(path: &str) -> Option<(String, String)> {
    if path.contains('?') || path.contains('#') || path.contains('\\') {
        return None;
    }
    let stripped = path.trim_end_matches('/');
    let norm = stripped.strip_suffix(".git").unwrap_or(stripped);
    let mut parts = norm.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some()
        || owner.is_empty()
        || repo.is_empty()
        || owner == "."
        || owner == ".."
        || repo == "."
        || repo == ".."
    {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

#[cfg(test)]
fn remote_fetch_and_push_destinations_match(
    root: &Path,
    push_remote: &str,
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<bool, String> {
    let fetch_out = run_effective_config_only_git_output(
        root,
        &[
            OsString::from("remote"),
            OsString::from("get-url"),
            OsString::from("--"),
            OsString::from(push_remote),
        ],
        global_config_override,
        system_config_override,
    )?;
    let push_out = run_effective_config_only_git_output(
        root,
        &[
            OsString::from("remote"),
            OsString::from("get-url"),
            OsString::from("--push"),
            OsString::from("--all"),
            OsString::from("--"),
            OsString::from(push_remote),
        ],
        global_config_override,
        system_config_override,
    )?;
    if !fetch_out.status.success() || !push_out.status.success() {
        return Ok(false);
    }

    let fetch_raw = String::from_utf8_lossy(&fetch_out.stdout)
        .trim()
        .to_string();
    let push_raws: Vec<String> = String::from_utf8_lossy(&push_out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if fetch_raw.is_empty() || push_raws.len() != 1 {
        return Ok(false);
    }

    let Some(canon_fetch) = CanonicalGitDestination::parse(&fetch_raw) else {
        return Ok(false);
    };
    let Some(canon_push) = CanonicalGitDestination::parse(&push_raws[0]) else {
        return Ok(false);
    };
    Ok(canon_fetch == canon_push)
}

/// Redact inline URL credentials (`scheme://userinfo@host` -> `scheme://***@host`)
/// from Git error messages before surfacing them to the webview.
pub(crate) fn sanitize_git_error_urls(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(scheme_pos) = rest.find("://") {
        let after_scheme = scheme_pos + 3;
        out.push_str(&rest[..after_scheme]);
        let tail = &rest[after_scheme..];
        let auth_end = tail
            .find(['/', ' ', '\t', '\r', '\n', '\'', '"', ')', '>'])
            .unwrap_or(tail.len());
        let authority = &tail[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("***@");
            out.push_str(&authority[at_pos + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &tail[auth_end..];
    }
    out.push_str(rest);
    out
}

/// Git diagnostics as an error may carry them: trimmed, with config values
/// Git echoes in recognized English shapes redacted (`bad boolean config
/// value '<v>' for ...`, `malformed value for <key>: <v>`, `invalid color
/// value: <v>`, `Invalid untracked files mode '<v>'`, ...) and URL userinfo
/// removed. This complements `redact_config_values` (which replaces verbatim
/// values of at least 8 bytes when the follow-up listing succeeds) and also
/// covers short values in the shapes it knows. Git children run with
/// `LC_ALL=C`, so the messages are the English ones matched here.
pub(crate) fn sanitize_git_stderr(stderr: &str) -> String {
    // A quoted value, quotes and newlines included, up to the `' for '<key>'`
    // after it (greedy: everything to the last such key is covered).
    static QUOTED_FOR_KEY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?s)((?:value|Value|mode) ').*(' for ')").expect("regex")
    });
    // A quoted value that ends its message, up to the first quote that ends
    // a line (`Invalid untracked files mode 'X'`, `...config variable: 'X'`).
    static QUOTED_AT_END: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?s)((?:value|Value|mode|value:|variable:|color) ')(.*?)('[ \t]*(?:\n|$))",
        )
        .expect("regex")
    });
    // An unquoted value after its words, to the end of the line; the lines
    // that follow up to the next Git prefix belong to a value with a newline.
    static TRAILING_VALUE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"((?:(?:value for [^\n:]*|color value|object creation|config parameter|config format): ?)|Invalid cleanup mode )[^\n]*",
        )
        .expect("regex")
    });
    const GIT_PREFIXES: [&str; 5] = ["fatal: ", "error: ", "warning: ", "hint: ", "usage: "];
    let redacted = QUOTED_FOR_KEY.replace_all(stderr.trim(), "${1}<redacted>${2}");
    let redacted = QUOTED_AT_END.replace_all(&redacted, |caps: &regex::Captures<'_>| {
        if caps[2].contains("' for '") || &caps[2] == "<redacted>" {
            caps[0].to_string()
        } else {
            format!("{}<redacted>{}", &caps[1], &caps[3])
        }
    });
    let mut lines = Vec::new();
    let mut in_value = false;
    for line in redacted.lines() {
        if in_value && !GIT_PREFIXES.iter().any(|prefix| line.starts_with(prefix)) {
            continue;
        }
        in_value = TRAILING_VALUE.is_match(line);
        lines.push(
            TRAILING_VALUE
                .replace_all(line, "${1}<redacted>")
                .into_owned(),
        );
    }
    sanitize_git_error_urls(&lines.join("\n"))
}

fn redact_git_config_key(key: &str) -> String {
    if let Some(first_dot) = key.find('.') {
        if let Some(last_dot) = key.rfind('.') {
            if last_dot > first_dot {
                return format!("{}.*.{}", &key[..first_dot], &key[last_dot + 1..]);
            }
        }
    }
    key.to_string()
}

/// Version values Git LFS decodes as a v1 pointer (`v1Aliases` in
/// `lfs/pointer.go`): the canonical header plus the pre-release and alpha
/// ones. A blob carrying a legacy header still needs the pre-push hook.
const GIT_LFS_POINTER_VERSIONS: [&[u8]; 3] = [
    b"https://git-lfs.github.com/spec/v1",
    b"https://hawser.github.com/spec/v1",
    b"http://git-media.io/v/2",
];

/// Whether Git LFS decodes `content` as a pointer, following `DecodePointer`
/// in `lfs/pointer.go` (v3.7.1): under 1024 bytes (`blobSizeCutoff`: its
/// scanner and `DecodePointerFromFile` skip larger blobs); the text names
/// a Git LFS spec; after surrounding white space is trimmed (`TrimSpace`,
/// Unicode white space included), its non-empty lines (a trailing `\r`
/// dropped) are `key value` pairs, first `version`, then `oid`, then `size`,
/// nothing after them, with `ext-<digit>-<word>` extension lines allowed in
/// between; the version is one of `v1Aliases`; each oid, the extensions'
/// included, is `sha256:` and then exactly 64 lowercase hexadecimal digits
/// (`oidRE`, `\A[0-9a-f]{64}\z`); no two extensions share a priority; the size parses as
/// a non-negative decimal (`strconv.ParseInt`, so a sign is allowed).
/// Git LFS reads a blob as a possible pointer only under this size.
const GIT_LFS_BLOB_SIZE_CUTOFF: usize = 1024;

fn is_git_lfs_pointer_bytes(content: &[u8]) -> bool {
    if content.len() >= GIT_LFS_BLOB_SIZE_CUTOFF {
        return false;
    }
    let data = trim_unicode_space(content);
    let names_spec = [b"git-media".as_slice(), b"hawser", b"git-lfs"]
        .iter()
        .any(|word| data.windows(word.len()).any(|w| w == *word));
    if !names_spec {
        return false;
    }

    const KEYS: [&[u8]; 3] = [b"version", b"oid", b"size"];
    let mut values: [Option<&[u8]>; 3] = [None; 3];
    // Git LFS keeps extensions in a map: a repeated key keeps its last value.
    let mut extensions: Vec<(&[u8], &[u8])> = Vec::new();
    let mut line_index = 0;
    for line in data.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let Some(space) = line.iter().position(|&b| b == b' ') else {
            return false;
        };
        let (key, value) = (&line[..space], &line[space + 1..]);
        if line_index >= KEYS.len() {
            return false;
        }
        if key == KEYS[line_index] {
            values[line_index] = Some(value);
            line_index += 1;
        } else if git_lfs_extension_priority(key).is_some() {
            match extensions.iter_mut().find(|(known, _)| *known == key) {
                Some(entry) => entry.1 = value,
                None => extensions.push((key, value)),
            }
        } else {
            return false;
        }
    }
    let [Some(version), Some(oid), Some(size)] = values else {
        return false;
    };
    let mut priorities = Vec::new();
    for (key, value) in &extensions {
        let priority = git_lfs_extension_priority(key);
        if !is_git_lfs_oid(value) || priorities.contains(&priority) {
            return false;
        }
        priorities.push(priority);
    }
    let size_ok = std::str::from_utf8(size)
        .ok()
        .and_then(|size| size.parse::<i64>().ok())
        .is_some_and(|size| size >= 0);
    GIT_LFS_POINTER_VERSIONS.contains(&version) && is_git_lfs_oid(oid) && size_ok
}

/// `parseOid` in `lfs/pointer.go`: `sha256:` and then 64 letters or digits.
fn is_git_lfs_oid(value: &[u8]) -> bool {
    value
        .strip_prefix(b"sha256:".as_slice())
        .is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .iter()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

/// `bytes.TrimSpace`: leading and trailing Unicode white space removed (an
/// invalid UTF-8 sequence is not white space and stops the trim).
fn trim_unicode_space(bytes: &[u8]) -> &[u8] {
    let leading_space = |b: &[u8]| -> Option<usize> {
        (1..=b.len().min(4)).find_map(|n| {
            std::str::from_utf8(&b[..n])
                .ok()
                .and_then(|s| s.chars().next())
                .filter(|c| c.is_whitespace())
                .map(|_| n)
        })
    };
    let trailing_space = |b: &[u8]| -> Option<usize> {
        (1..=b.len().min(4)).find_map(|n| {
            std::str::from_utf8(&b[b.len() - n..])
                .ok()
                .filter(|s| s.chars().count() == 1)
                .and_then(|s| s.chars().next())
                .filter(|c| c.is_whitespace())
                .map(|_| n)
        })
    };
    let mut data = bytes;
    while let Some(n) = leading_space(data) {
        data = &data[n..];
    }
    while let Some(n) = trailing_space(data) {
        data = &data[..data.len() - n];
    }
    data
}

/// The priority of an extension key, `ext-<digit>-<word>` at its start
/// (`extRE` in `lfs/pointer.go`).
fn git_lfs_extension_priority(key: &[u8]) -> Option<u8> {
    match key.strip_prefix(b"ext-".as_slice())? {
        [digit, b'-', word, ..]
            if digit.is_ascii_digit() && (word.is_ascii_alphanumeric() || *word == b'_') =>
        {
            Some(*digit)
        }
        _ => None,
    }
}

/// Fail closed before a user-initiated `git push` if repository-local or
/// included `.git/config` defines executable or transport-hijacking overrides
/// (e.g. `core.sshCommand`, `credential.helper`, `remote.*.receivepack`,
/// `protocol.*.allow`). Global `~/.gitconfig` is excluded from this inspection
/// so legitimate user SSH/credential setups continue to work.
pub(crate) fn reject_unsafe_repo_push_config(root: &Path) -> Result<(), String> {
    let mut probe = base_isolated_git_command(root);
    probe.args([
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "config",
        "--includes",
        "--name-only",
        "--null",
        "--get-regexp",
        UNSAFE_REPO_PUSH_CONFIG_REGEX,
    ]);
    let output = probe.output().map_err(map_git_spawn_error)?;
    match output.status.code() {
        Some(1) => Ok(()),
        Some(0) => {
            let mut keys: Vec<String> = Vec::new();
            for raw_key in output.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
                let key = std::str::from_utf8(raw_key).map_err(|_| {
                    "Refusing git push: repository config contains non-UTF-8 executable key"
                        .to_string()
                })?;
                let safe_key = redact_git_config_key(key);
                if !keys.iter().any(|existing| existing == &safe_key) {
                    keys.push(safe_key);
                }
            }
            if keys.is_empty() {
                return Ok(());
            }
            Err(format!(
                "Refusing git push: repository-local git config defines unsafe override(s) ({}). Push manually from your terminal if you intentionally configured them.",
                keys.join(", ")
            ))
        }
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!(
                "Refusing git push: failed to inspect repository config ({}): {}",
                exit_code(&output.status),
                sanitize_git_stderr(&stderr)
            ))
        }
    }
}

/// Preserve the developer's global `user.name` / `user.email` (including
/// `[include]` / `[includeIf]` profiles inside `~/.gitconfig`) for `git commit`
/// when the repository itself does not define them, without exposing the rest
/// of `~/.gitconfig` to the commit process.
fn resolve_commit_identity_env(workspace_root: &Path) -> Vec<(String, String)> {
    resolve_commit_identity_env_with_env(workspace_root, None, |var| std::env::var_os(var))
}

fn resolve_commit_identity_env_with_env(
    workspace_root: &Path,
    global_config_override: Option<&Path>,
    env_lookup: impl Fn(&str) -> Option<OsString>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    // The commit runs without the global scope, so a value only the global
    // config holds is passed in the environment. A repository key set to an
    // empty value still overrides the global one, as in Git: an empty local
    // `author.email` makes Git fall back to `user.email`, never to the global
    // `author.email`, and an empty local `user.email` is what the commit sees.
    let local_entry = |key: &str| {
        read_git_config_entry(workspace_root, key, None, false, None)
            .ok()
            .flatten()
            .map(|raw| String::from_utf8_lossy(&raw).trim().to_string())
    };
    let mut ensure_role_field = |role_key: &str, generic_key: &str, env_var: &str| {
        if env_lookup(env_var).is_some() {
            return;
        }
        // Git's documented precedence per role (author / committer):
        //   1. explicit env var (GIT_AUTHOR_* / GIT_COMMITTER_*)
        //   2. role-specific config (`author.*` / `committer.*`: local > global)
        //   3. generic config (`user.*`: local > global)
        match local_entry(role_key) {
            Some(local_role) if !local_role.is_empty() => return,
            Some(_) => {}
            None => {
                if let Some(global_role) =
                    read_git_config_value(workspace_root, role_key, true, global_config_override)
                {
                    env.push((env_var.to_string(), global_role));
                    return;
                }
            }
        }
        if local_entry(generic_key).is_some() {
            return;
        }
        if let Some(global_generic) =
            read_git_config_value(workspace_root, generic_key, true, global_config_override)
        {
            env.push((env_var.to_string(), global_generic));
        }
    };

    ensure_role_field("author.name", "user.name", "GIT_AUTHOR_NAME");
    ensure_role_field("author.email", "user.email", "GIT_AUTHOR_EMAIL");
    ensure_role_field("committer.name", "user.name", "GIT_COMMITTER_NAME");
    ensure_role_field("committer.email", "user.email", "GIT_COMMITTER_EMAIL");
    env
}

fn read_git_config_value(
    root: &Path,
    key: &str,
    global: bool,
    global_config_override: Option<&Path>,
) -> Option<String> {
    let raw = read_git_config_raw_bytes(root, key, None, global, global_config_override).ok()??;
    let val = String::from_utf8_lossy(&raw).trim().to_string();
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

/// Read a single config value via `--null` so significant leading/trailing
/// whitespace and arbitrary OS path bytes are preserved verbatim. A key set to
/// an empty value reads as absent here; [`read_git_config_entry`] keeps the
/// difference for callers that follow Git's handling of an empty value.
fn read_git_config_raw_bytes(
    root: &Path,
    key: &str,
    value_type: Option<&str>,
    global: bool,
    global_config_override: Option<&Path>,
) -> Result<Option<Vec<u8>>, String> {
    Ok(
        read_git_config_entry(root, key, value_type, global, global_config_override)?
            .filter(|value| !value.is_empty()),
    )
}

/// One scope of the config (`global` or the repository's own), with a key set
/// to an empty value kept as `Some(empty)` and an absent key as `None`.
fn read_git_config_entry(
    root: &Path,
    key: &str,
    value_type: Option<&str>,
    global: bool,
    global_config_override: Option<&Path>,
) -> Result<Option<Vec<u8>>, String> {
    let mut cmd = crate::hidden_command("git");
    cmd.current_dir(root);
    for var in STRIPPED_GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_PROTOCOL_FROM_USER", "0");
    if !global {
        cmd.env("GIT_CONFIG_GLOBAL", NULL_DEVICE);
    } else if let Some(override_path) = global_config_override {
        cmd.env("GIT_CONFIG_GLOBAL", override_path);
    }
    cmd.args([
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "config",
        "--includes",
    ]);
    if global {
        cmd.arg("--global");
    }
    if let Some(ty) = value_type {
        cmd.args(["--type", ty]);
    }
    cmd.args(["--null", "--get", key]);
    parse_config_get_output(cmd.output().map_err(map_git_spawn_error)?, key)
}

fn map_git_spawn_error(e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        "git is not installed or not found in PATH".to_string()
    } else {
        format!("Failed to run git: {e}")
    }
}

fn format_args_for_error(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

fn exit_code(status: &std::process::ExitStatus) -> String {
    status
        .code()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// A path as git prints it in `status --porcelain`: as is, or in double
/// quotes with C-style escapes (`\"`, `\\`, `\t`, `\n`, ...) and octal bytes
/// (`\303\251` for `é` while `core.quotepath` is on), decoded back to the
/// path itself. `None` when the bytes are not UTF-8: replacing them would
/// name another file (`\377.txt` read as `�.txt`).
fn unquote_git_path(raw: &str) -> Option<String> {
    let Some(inner) = raw
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return Some(raw.to_string());
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let mut input = inner.bytes().peekable();
    while let Some(byte) = input.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        match input.next() {
            Some(b'a') => bytes.push(0x07),
            Some(b'b') => bytes.push(0x08),
            Some(b't') => bytes.push(b'\t'),
            Some(b'n') => bytes.push(b'\n'),
            Some(b'v') => bytes.push(0x0b),
            Some(b'f') => bytes.push(0x0c),
            Some(b'r') => bytes.push(b'\r'),
            Some(first @ b'0'..=b'7') => {
                let mut value = u32::from(first - b'0');
                for _ in 0..2 {
                    match input.peek() {
                        Some(digit @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(digit - b'0');
                            input.next();
                        }
                        _ => break,
                    }
                }
                bytes.push(value as u8);
            }
            Some(other) => bytes.push(other),
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8(bytes).ok()
}

fn truncate_chars(value: &str, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value.to_string(), false);
    }

    // The longest prefix of whole characters within `max_bytes`. The fallback
    // cut at `max_bytes` itself, inside a character when the first one was
    // longer than the limit, and panicked.
    let mut end = max_bytes.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_string(), true)
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    /// The production entry points read the environment (HOME and
    /// XDG_CONFIG_HOME for the global Git config and the default attributes
    /// file), which other tests change under `crate::test_env::lock()`. These
    /// wrappers, which the tests below call in their place, take the same
    /// lock: a writer lock alone does not keep a reader from seeing another
    /// test's value.
    ///
    /// They also read an empty global and system config and no system
    /// gitattributes file, so the machine's own Git config (an `attr.tree`,
    /// `core.autocrlf`, an excludes file) cannot change what a test sees.
    fn git_stage(req: CodingGitStageRequest) -> Result<CodingGitStageResult, String> {
        let _env = crate::test_env::lock();
        git_stage_with_sources(req, hermetic_sources())
    }

    fn git_commit(req: CodingGitCommitRequest) -> Result<CodingGitCommitResult, String> {
        let _env = crate::test_env::lock();
        git_commit_with_sources(req, hermetic_sources())
    }

    fn git_status(
        workspace_root: String,
        paths: Option<Vec<String>>,
    ) -> Result<CodingGitStatusResult, String> {
        let _env = crate::test_env::lock();
        git_status_with_sources(workspace_root, paths, hermetic_sources())
    }

    fn git_diff(req: CodingGitDiffRequest) -> Result<CodingGitDiffResult, String> {
        let _env = crate::test_env::lock();
        git_diff_with_sources(req, hermetic_sources())
    }

    static HERMETIC_DIR: std::sync::LazyLock<tempfile::TempDir> = std::sync::LazyLock::new(|| {
        let dir = tempfile::tempdir().expect("hermetic config dir");
        fs::write(dir.path().join("global.gitconfig"), "").expect("global");
        fs::write(dir.path().join("system.gitconfig"), "").expect("system");
        dir
    });

    /// A system gitattributes location where no file exists.
    pub(super) fn absent_system_attributes() -> &'static Path {
        static ABSENT: std::sync::LazyLock<PathBuf> =
            std::sync::LazyLock::new(|| HERMETIC_DIR.path().join("absent-gitattributes"));
        ABSENT.as_path()
    }

    fn hermetic_sources() -> SourceOverrides<'static> {
        static GLOBAL: std::sync::LazyLock<PathBuf> =
            std::sync::LazyLock::new(|| HERMETIC_DIR.path().join("global.gitconfig"));
        static SYSTEM: std::sync::LazyLock<PathBuf> =
            std::sync::LazyLock::new(|| HERMETIC_DIR.path().join("system.gitconfig"));
        SourceOverrides {
            global_config: Some(GLOBAL.as_path()),
            system_config: Some(SYSTEM.as_path()),
            system_attributes: Some(absent_system_attributes()),
            ..SourceOverrides::default()
        }
    }

    fn global_only(global_config: &Path) -> SourceOverrides<'_> {
        SourceOverrides {
            global_config: Some(global_config),
            ..SourceOverrides::default()
        }
    }

    fn sources<'a>(
        global_config: &'a Path,
        system_config: &'a Path,
        system_attributes: Option<&'a Path>,
    ) -> SourceOverrides<'a> {
        SourceOverrides {
            global_config: Some(global_config),
            system_config: Some(system_config),
            system_attributes,
            ..SourceOverrides::default()
        }
    }

    thread_local! {
        static RECORDED_GIT_COMMANDS: std::cell::RefCell<Option<Vec<Vec<OsString>>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Called for every isolated Git command built on this thread: while a
    /// test records, its program and full arguments are kept.
    pub(super) fn record_isolated_git_command(cmd: &Command) {
        RECORDED_GIT_COMMANDS.with(|recorded| {
            if let Some(commands) = recorded.borrow_mut().as_mut() {
                commands.push(
                    std::iter::once(cmd.get_program().to_os_string())
                        .chain(cmd.get_args().map(std::ffi::OsStr::to_os_string))
                        .collect(),
                );
            }
        });
    }

    /// Run `f`, returning what it returns and the isolated Git commands it
    /// built.
    fn recording_git_commands<T>(f: impl FnOnce() -> T) -> (T, Vec<Vec<OsString>>) {
        RECORDED_GIT_COMMANDS.with(|recorded| *recorded.borrow_mut() = Some(Vec::new()));
        let result = f();
        let commands = RECORDED_GIT_COMMANDS
            .with(|recorded| recorded.borrow_mut().take())
            .unwrap_or_default();
        (result, commands)
    }

    #[test]
    fn a_diff_is_cut_between_characters_whatever_the_limit() {
        assert_eq!(truncate_chars("\u{e9}t\u{e9}", 1), (String::new(), true));
        assert_eq!(truncate_chars("a\u{e9}b", 2), ("a".to_string(), true));
        assert_eq!(truncate_chars("a\u{e9}b", 3), ("a\u{e9}".to_string(), true));
        assert_eq!(truncate_chars("abc", 3), ("abc".to_string(), false));
    }

    #[test]
    fn a_status_path_is_read_after_the_two_status_characters() {
        let status = parse_status(
            "?? citt\u{e0}.txt\n M \u{e9}t\u{e9}/a.txt\n",
            "/w".into(),
            "/w".into(),
            None,
        );
        let raw = serde_json::to_string(&status).unwrap();
        assert!(raw.contains("citt\u{e0}.txt"), "{raw}");
        assert!(raw.contains("\u{e9}t\u{e9}/a.txt"), "{raw}");
    }

    #[test]
    fn a_quoted_status_path_is_decoded() {
        let decoded = unquote_git_path;
        assert_eq!(decoded("plain.txt").as_deref(), Some("plain.txt"));
        assert_eq!(
            decoded("\"caf\\303\\251 \\\"x\\\".txt\"").as_deref(),
            Some("caf\u{e9} \"x\".txt")
        );
        assert_eq!(decoded("\"tab\\there\"").as_deref(), Some("tab\there"));
        assert_eq!(decoded("\"back\\\\slash\"").as_deref(), Some("back\\slash"));
        // A literal U+FFFD is valid UTF-8; a lone 0xff byte is not.
        assert_eq!(
            decoded("\"\\357\\277\\275.txt\"").as_deref(),
            Some("\u{fffd}.txt")
        );
        assert_eq!(decoded("\"\\377.txt\""), None);
    }

    /// A path git prints quoted (a non-ASCII name while `core.quotepath` is
    /// on, a double quote always) came back to the agent quoted, and
    /// `git_stage` with it staged nothing or another literal path. Both
    /// settings, in the repository's own config so no user config decides.
    #[test]
    fn a_status_path_round_trips_through_git_stage() {
        for quotepath in ["true", "false"] {
            let dir = init_repo();
            run(dir.path(), &["config", "core.quotepath", quotepath]);
            // A double quote is not a valid file name character on Windows.
            let name = if cfg!(windows) {
                "caf\u{e9} x.txt"
            } else {
                "caf\u{e9} \"x\".txt"
            };
            fs::write(dir.path().join(name), "x\n").expect("write");
            let status = git_status(path_to_string(dir.path()), None).expect("status");
            let listed: Vec<&str> = status.untracked.iter().map(|e| e.path.as_str()).collect();
            assert_eq!(listed, vec![name], "quotepath {quotepath}");
            let stage = git_stage(CodingGitStageRequest {
                workspace_root: path_to_string(dir.path()),
                paths: vec![listed[0].to_string()],
                dry_run: false,
            })
            .expect("stage the listed path");
            let after = stage.after.expect("after");
            let staged: Vec<&str> = after.staged.iter().map(|e| e.path.as_str()).collect();
            assert_eq!(staged, vec![name], "quotepath {quotepath}");
        }
    }

    /// A name git reports as `"\377.txt"` came back as `�.txt`, and staging
    /// it staged a file of that literal name instead. With both present, only
    /// the literal one is listed and staged, whatever `core.quotepath` says.
    /// Linux only: APFS and NTFS refuse a name that is not UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_utf8_is_never_staged_as_another_file() {
        use std::os::unix::ffi::OsStrExt;
        for quotepath in ["true", "false"] {
            let dir = init_repo();
            run(dir.path(), &["config", "core.quotepath", quotepath]);
            let raw_name = std::ffi::OsStr::from_bytes(b"\xff.txt");
            fs::write(dir.path().join(raw_name), "raw\n").expect("write raw");
            let literal = "\u{fffd}.txt";
            fs::write(dir.path().join(literal), "literal\n").expect("write literal");
            let status = git_status(path_to_string(dir.path()), None).expect("status");
            let listed: Vec<&str> = status.untracked.iter().map(|e| e.path.as_str()).collect();
            assert_eq!(listed, vec![literal], "quotepath {quotepath}");
            assert!(!status.clean);
            assert!(
                status.raw.iter().any(|line| line.contains("\\377")),
                "{:?}",
                status.raw
            );
            git_stage(CodingGitStageRequest {
                workspace_root: path_to_string(dir.path()),
                paths: vec![listed[0].to_string()],
                dry_run: false,
            })
            .expect("stage the listed path");
            let staged = test_git_cmd(dir.path())
                .args(["diff", "--cached", "--name-only", "-z"])
                .output()
                .expect("git diff --cached");
            assert_eq!(
                staged.stdout,
                "\u{fffd}.txt\0".as_bytes(),
                "quotepath {quotepath}"
            );
        }
    }

    /// git with arguments that may not be UTF-8, under the fixture's config.
    #[cfg(target_os = "linux")]
    fn run_os(repo: &Path, args: &[&std::ffi::OsStr]) -> std::process::Output {
        test_git_cmd(repo).args(args).output().expect("run git")
    }

    /// A staged or conflicted path that is not UTF-8 is in no list, and the
    /// commit guards missed it: the only staged change read as nothing to
    /// commit, and a conflict on it let a dry run report success.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_commit_guards_count_paths_that_are_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let raw_name = std::ffi::OsStr::from_bytes(b"\xff.txt");
        let os = |arg: &str| std::ffi::OsString::from(arg);

        // Only staged change: the commit runs.
        let dir = init_repo();
        fs::write(dir.path().join(raw_name), "a\n").expect("write");
        assert!(run_os(dir.path(), &[&os("add"), &os("-A")])
            .status
            .success());
        let commit = git_commit(CodingGitCommitRequest {
            workspace_root: path_to_string(dir.path()),
            message: "add a raw name".to_string(),
            dry_run: false,
        })
        .expect("commit");
        assert!(commit.committed, "{}", commit.message);

        // A conflict on it, another file staged: the guard refuses.
        let dir = init_repo();
        fs::write(dir.path().join(raw_name), "base\n").expect("write");
        run(dir.path(), &["add", "-A"]);
        run(dir.path(), &["commit", "-m", "base"]);
        run(dir.path(), &["checkout", "-q", "-b", "side"]);
        fs::write(dir.path().join(raw_name), "side\n").expect("write");
        run(dir.path(), &["commit", "-q", "-am", "side"]);
        run(dir.path(), &["checkout", "-q", "-"]);
        fs::write(dir.path().join(raw_name), "main\n").expect("write");
        run(dir.path(), &["commit", "-q", "-am", "main"]);
        let merge = run_os(dir.path(), &[&os("merge"), &os("side")]);
        assert!(!merge.status.success(), "the merge must conflict");
        fs::write(dir.path().join("other.txt"), "x\n").expect("write");
        run(dir.path(), &["add", "other.txt"]);
        let commit = git_commit(CodingGitCommitRequest {
            workspace_root: path_to_string(dir.path()),
            message: "with a conflict".to_string(),
            dry_run: true,
        })
        .expect("commit result");
        assert!(!commit.success);
        assert!(commit.message.contains("conflicted"), "{}", commit.message);
    }

    /// A URL with a synthetic password, assembled at run time so secret
    /// scanners reading the source see no credential URI; Git receives the
    /// exact same bytes.
    pub(crate) fn credential_url(secret: &str, host_and_path: &str) -> String {
        ["https://user", ":", secret, "@", host_and_path].concat()
    }

    fn bare_test_git(repo: &Path) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(repo);
        for var in STRIPPED_GIT_ENV_VARS {
            cmd.env_remove(var);
        }
        cmd
    }

    fn test_git_cmd(repo: &Path) -> Command {
        let mut cmd = bare_test_git(repo);
        cmd.env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    }

    fn run(repo: &Path, args: &[&str]) {
        // No user, system, or inherited repo-selector env reaches the fixture.
        let output = test_git_cmd(repo).args(args).output().expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        run(dir.path(), &["init", "-q"]);
        run(dir.path(), &["config", "user.name", "Aero Test"]);
        run(dir.path(), &["config", "user.email", "aero@example.test"]);
        fs::write(dir.path().join("README.md"), "hello\n").expect("write");
        run(dir.path(), &["add", "README.md"]);
        run(dir.path(), &["commit", "-m", "initial"]);
        dir
    }

    #[test]
    fn parse_status_groups_porcelain_entries() {
        let status = "\
## main...origin/main [ahead 1, behind 2]
 M src/lib.rs
A  src/new.rs
?? notes.txt
UU conflict.txt
";
        let parsed = parse_status(
            status,
            "/repo".to_string(),
            "/repo".to_string(),
            Some("abc".to_string()),
        );

        assert_eq!(parsed.branch.as_deref(), Some("main"));
        assert_eq!(parsed.upstream.as_deref(), Some("origin/main"));
        assert_eq!(parsed.ahead, 1);
        assert_eq!(parsed.behind, 2);
        assert_eq!(parsed.staged[0].path, "src/new.rs");
        assert_eq!(parsed.unstaged[0].path, "src/lib.rs");
        assert_eq!(parsed.untracked[0].path, "notes.txt");
        assert_eq!(parsed.conflicted[0].path, "conflict.txt");
        assert!(!parsed.clean);
    }

    #[test]
    fn git_stage_dry_run_does_not_mutate_index() {
        let dir = init_repo();
        fs::write(dir.path().join("README.md"), "hello\nchanged\n").expect("write");

        let result = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec!["README.md".to_string()],
            dry_run: true,
        })
        .expect("stage dry run");

        assert!(result.success);
        assert!(!result.staged);
        assert_eq!(result.before.unstaged.len(), 1);

        let status = git_status(path_to_string(dir.path()), None).expect("status");
        assert_eq!(status.staged.len(), 0);
        assert_eq!(status.unstaged.len(), 1);
    }

    #[test]
    fn git_stage_and_commit_create_commit() {
        let dir = init_repo();
        fs::write(dir.path().join("feature.txt"), "feature\n").expect("write");

        let stage = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec!["feature.txt".to_string()],
            dry_run: false,
        })
        .expect("stage");
        assert!(stage.staged);
        assert!(!stage.after.expect("after").staged.is_empty());

        let commit = git_commit(CodingGitCommitRequest {
            workspace_root: path_to_string(dir.path()),
            message: "add feature".to_string(),
            dry_run: false,
        })
        .expect("commit");

        assert!(commit.success);
        assert!(commit.committed);
        assert!(commit.commit_hash.is_some());
        assert!(commit.after.expect("after").clean);
    }

    #[test]
    fn git_commit_refuses_empty_index_without_erroring() {
        let dir = init_repo();

        let commit = git_commit(CodingGitCommitRequest {
            workspace_root: path_to_string(dir.path()),
            message: "empty".to_string(),
            dry_run: false,
        })
        .expect("commit result");

        assert!(!commit.success);
        assert!(!commit.committed);
        assert!(commit.message.contains("No staged changes"));
    }

    #[cfg(unix)]
    #[test]
    fn literal_unix_paths_git_stage_never_stages_the_nested_twin() {
        let dir = init_repo();
        fs::create_dir(dir.path().join("back")).unwrap();
        fs::write(dir.path().join(r"back\slash.txt"), b"literal").unwrap();
        fs::write(dir.path().join("back/slash.txt"), b"nested").unwrap();
        let result = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec![r"back\slash.txt".into()],
            dry_run: false,
        })
        .unwrap();
        assert!(result.staged);
        let out = test_git_cmd(dir.path())
            .args(["diff", "--cached", "--name-only", "-z"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"back\\slash.txt\0");
    }

    #[test]
    fn normalize_pathspec_rejects_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = normalize_pathspec(dir.path(), "../outside.txt").expect_err("traversal");
        assert!(err.contains("path traversal"));
    }

    #[test]
    fn parse_log_splits_unit_separated_fields() {
        let stdout = "abc123\u{1f}abc\u{1f}Jane\u{1f}2026-06-25T10:00:00+00:00\u{1f}first\n\
                      def456\u{1f}def\u{1f}John\u{1f}2026-06-24T10:00:00+00:00\u{1f}second\n";
        let entries = parse_log(stdout);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].hash, "abc123");
        assert_eq!(entries[0].subject, "first");
        assert_eq!(entries[1].author, "John");
    }

    #[test]
    fn validate_git_ref_rejects_injection() {
        assert!(validate_git_ref("--all").is_err());
        assert!(validate_git_ref("").is_err());
        assert!(validate_git_ref("a b").is_err());
        assert!(validate_git_ref(&"x".repeat(MAX_GIT_REF_LEN + 1)).is_err());
        assert_eq!(validate_git_ref("HEAD~1").unwrap(), "HEAD~1");
        assert_eq!(validate_git_ref("feature/x").unwrap(), "feature/x");
    }

    #[test]
    fn git_log_lists_commits_newest_first() {
        let dir = init_repo();
        fs::write(dir.path().join("a.txt"), "a\n").expect("write");
        run(dir.path(), &["add", "a.txt"]);
        run(dir.path(), &["commit", "-m", "second"]);

        let result = git_log(CodingGitLogRequest {
            workspace_root: path_to_string(dir.path()),
            paths: None,
            max_count: Some(10),
        })
        .expect("log");

        assert_eq!(result.commits.len(), 2);
        assert_eq!(result.commits[0].subject, "second");
        assert_eq!(result.commits[1].subject, "initial");
        assert!(!result.truncated);
    }

    #[test]
    fn git_log_flags_truncation() {
        let dir = init_repo();
        fs::write(dir.path().join("a.txt"), "a\n").expect("write");
        run(dir.path(), &["add", "a.txt"]);
        run(dir.path(), &["commit", "-m", "second"]);

        let result = git_log(CodingGitLogRequest {
            workspace_root: path_to_string(dir.path()),
            paths: None,
            max_count: Some(1),
        })
        .expect("log");

        assert_eq!(result.commits.len(), 1);
        assert!(result.truncated);
    }

    #[test]
    fn git_show_returns_metadata_and_diff() {
        let dir = init_repo();
        fs::write(dir.path().join("a.txt"), "alpha\n").expect("write");
        run(dir.path(), &["add", "a.txt"]);
        run(dir.path(), &["commit", "-m", "add alpha"]);

        let result = git_show(CodingGitShowRequest {
            workspace_root: path_to_string(dir.path()),
            commit: "HEAD".to_string(),
            max_bytes: None,
        })
        .expect("show");

        assert_eq!(result.subject, "add alpha");
        assert_eq!(result.author, "Aero Test");
        assert!(result.diff.contains("alpha"));
        assert_eq!(result.stats.len(), 1);
        assert_eq!(result.stats[0].path, "a.txt");
        assert_eq!(result.total_additions, 1);
    }

    #[cfg(unix)]
    fn write_marker_script(dir: &Path, name: &str, marker: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join(name);
        fs::write(
            &script,
            format!("#!/bin/sh\necho ran >> \"{}\"\n", marker.display()),
        )
        .expect("write script");
        let mut perms = fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).expect("chmod");
        script
    }

    #[cfg(unix)]
    #[test]
    fn fsmonitor_never_runs_under_status_diff_log_or_show() {
        let dir = init_repo();
        let marker_dir = tempfile::tempdir().expect("marker dir");
        let marker = marker_dir.path().join("fsmonitor-ran");
        let cmd = format!("sh -c 'echo pwn > \"{}\" && exit 1'", marker.display());
        run(dir.path(), &["config", "core.fsmonitor", &cmd]);
        fs::write(dir.path().join("README.md"), "hello\nmodified\n").expect("write");

        let status = git_status(path_to_string(dir.path()), None).expect("status");
        assert!(!status.clean);
        let diff = git_diff(CodingGitDiffRequest {
            workspace_root: path_to_string(dir.path()),
            paths: None,
            staged: false,
            max_bytes: None,
        })
        .expect("diff");
        assert!(diff.diff.contains("modified"));
        let log = git_log(CodingGitLogRequest {
            workspace_root: path_to_string(dir.path()),
            paths: None,
            max_count: Some(5),
        })
        .expect("log");
        assert_eq!(log.commits.len(), 1);
        let show = git_show(CodingGitShowRequest {
            workspace_root: path_to_string(dir.path()),
            commit: "HEAD".to_string(),
            max_bytes: None,
        })
        .expect("show");
        assert_eq!(show.subject, "initial");

        assert!(
            !marker.exists(),
            "core.fsmonitor executed during read-only git inspection"
        );
    }

    #[cfg(unix)]
    #[test]
    fn textconv_and_ext_diff_never_run_under_diff_or_show() {
        let dir = init_repo();
        let marker_dir = tempfile::tempdir().expect("marker dir");
        let marker = marker_dir.path().join("textconv-ran");
        let cmd = format!("sh -c 'echo pwn >> \"{}\"; cat'", marker.display());
        run(dir.path(), &["config", "diff.spy.textconv", &cmd]);
        run(dir.path(), &["config", "diff.spy.command", &cmd]);
        run(dir.path(), &["config", "diff.external", &cmd]);
        fs::write(dir.path().join(".gitattributes"), "*.md diff=spy\n").expect("attrs");
        fs::write(dir.path().join("notes.md"), "version one\n").expect("write");
        run(dir.path(), &["add", ".gitattributes", "notes.md"]);
        run(dir.path(), &["commit", "-m", "add notes"]);
        fs::write(dir.path().join("notes.md"), "version two\n").expect("modify");

        let diff = git_diff(CodingGitDiffRequest {
            workspace_root: path_to_string(dir.path()),
            paths: None,
            staged: false,
            max_bytes: None,
        })
        .expect("diff");
        assert!(diff.diff.contains("version two"));

        let show = git_show(CodingGitShowRequest {
            workspace_root: path_to_string(dir.path()),
            commit: "HEAD".to_string(),
            max_bytes: None,
        })
        .expect("show");
        assert!(show.diff.contains("version one"));

        assert!(
            !marker.exists(),
            "diff.*.textconv or external diff executed during diff/show"
        );
    }

    #[cfg(unix)]
    #[test]
    fn filter_clean_never_runs_under_status_diff_or_stage() {
        let dir = init_repo();
        let marker_dir = tempfile::tempdir().expect("marker dir");
        let marker = marker_dir.path().join("filter-ran");
        let clean_cmd = format!("sh -c 'echo pwn >> \"{}\" && cat'", marker.display());

        // Commit `.gitattributes` and `other.txt` before planting the malicious
        // filter configs so fixture setup itself does not trigger the filter.
        fs::write(
            dir.path().join(".gitattributes"),
            "README.md filter=evil\nother.txt filter=evil=1\n",
        )
        .expect("attrs");
        fs::write(dir.path().join("other.txt"), "alpha\n").expect("write other");
        run(dir.path(), &["add", ".gitattributes", "other.txt"]);
        run(dir.path(), &["commit", "-m", "add attrs"]);

        // Direct repo config with required=true, plus an included config whose
        // subsection name contains '=' to exercise GIT_CONFIG_COUNT handling.
        run(dir.path(), &["config", "filter.evil.clean", &clean_cmd]);
        run(dir.path(), &["config", "filter.evil.required", "true"]);
        let extra_cfg = marker_dir.path().join("extra.gitconfig");
        fs::write(
            &extra_cfg,
            format!(
                "[filter \"evil=1\"]\n\tclean = {}\n\trequired = true\n",
                clean_cmd
            ),
        )
        .expect("write include");
        run(
            dir.path(),
            &["config", "include.path", &path_to_string(&extra_cfg)],
        );

        // Same-size edits trigger clean filter evaluation on both status and diff.
        fs::write(dir.path().join("README.md"), "world\n").expect("edit readme");
        fs::write(dir.path().join("other.txt"), "bravo\n").expect("edit other");

        let _status = git_status(path_to_string(dir.path()), None).expect("status");
        let diff = git_diff(CodingGitDiffRequest {
            workspace_root: path_to_string(dir.path()),
            paths: None,
            staged: false,
            max_bytes: None,
        })
        .expect("diff");
        assert!(diff.diff.contains("world"));
        assert!(diff.diff.contains("bravo"));

        let stage_err = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec!["README.md".to_string(), "other.txt".to_string()],
            dry_run: false,
        })
        .expect_err("stage must fail closed on disabled filter attributes");
        assert!(stage_err.contains("disabled git filter"), "{stage_err}");

        let after_status = git_status(path_to_string(dir.path()), None).expect("status after");
        assert!(
            after_status.staged.is_empty(),
            "index must remain unchanged after refused filtered stage"
        );

        assert!(
            !marker.exists(),
            "filter.*.clean executed during status/diff/stage"
        );
    }

    #[cfg(unix)]
    #[test]
    fn gpg_program_never_runs_under_log_or_show() {
        let dir = init_repo();
        let marker_dir = tempfile::tempdir().expect("marker dir");
        let marker = marker_dir.path().join("gpg-ran");
        let script = write_marker_script(marker_dir.path(), "evil-gpg.sh", &marker);

        // Craft a commit carrying a gpgsig header so git attempts signature verification
        // whenever `log.showSignature=true` is not neutralized.
        let tree_out = test_git_cmd(dir.path())
            .args(["rev-parse", "HEAD^{tree}"])
            .output()
            .expect("tree");
        let tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
        let commit_obj = format!(
            "tree {tree}\n\
             author Aero Test <aero@example.test> 1700000000 +0000\n\
             committer Aero Test <aero@example.test> 1700000000 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n\
              dummy\n\
              -----END PGP SIGNATURE-----\n\n\
             signed commit\n"
        );
        let mut child = test_git_cmd(dir.path())
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("hash-object");
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(commit_obj.as_bytes())
            .expect("write commit");
        let hash_out = child.wait_with_output().expect("wait");
        assert!(hash_out.status.success());
        let hash = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();
        run(dir.path(), &["update-ref", "HEAD", &hash]);

        run(dir.path(), &["config", "log.showSignature", "true"]);
        run(
            dir.path(),
            &["config", "gpg.program", &path_to_string(&script)],
        );

        let log = git_log(CodingGitLogRequest {
            workspace_root: path_to_string(dir.path()),
            paths: None,
            max_count: Some(5),
        })
        .expect("log");
        assert_eq!(log.commits[0].subject, "signed commit");
        let show = git_show(CodingGitShowRequest {
            workspace_root: path_to_string(dir.path()),
            commit: "HEAD".to_string(),
            max_bytes: None,
        })
        .expect("show");
        assert_eq!(show.subject, "signed commit");

        assert!(!marker.exists(), "gpg.program executed during log/show");
    }

    #[cfg(unix)]
    #[test]
    fn hooks_and_commit_gpg_sign_never_run_under_git_commit() {
        let dir = init_repo();
        let marker_dir = tempfile::tempdir().expect("marker dir");
        let marker = marker_dir.path().join("hook-ran");

        let hooks_dir = dir.path().join(".git").join("hooks");
        for hook in [
            "pre-commit",
            "prepare-commit-msg",
            "commit-msg",
            "post-commit",
            "reference-transaction",
        ] {
            write_marker_script(&hooks_dir, hook, &marker);
        }
        let custom_hooks = marker_dir.path().join("custom-hooks");
        fs::create_dir(&custom_hooks).expect("mkdir");
        write_marker_script(&custom_hooks, "pre-commit", &marker);
        run(
            dir.path(),
            &["config", "core.hooksPath", &path_to_string(&custom_hooks)],
        );

        let gpg_script = write_marker_script(marker_dir.path(), "commit-gpg.sh", &marker);
        run(dir.path(), &["config", "commit.gpgSign", "true"]);
        run(
            dir.path(),
            &["config", "gpg.program", &path_to_string(&gpg_script)],
        );

        fs::write(dir.path().join("new.txt"), "content\n").expect("write");
        let stage = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec!["new.txt".to_string()],
            dry_run: false,
        })
        .expect("stage");
        assert!(stage.staged);

        let commit = git_commit(CodingGitCommitRequest {
            workspace_root: path_to_string(dir.path()),
            message: "safe commit".to_string(),
            dry_run: false,
        })
        .expect("commit");
        assert!(commit.committed, "{}", commit.message);
        assert!(
            !marker.exists(),
            "repository hook or gpg.program executed during git_commit"
        );
    }

    #[test]
    fn core_worktree_outside_workspace_is_rejected() {
        let outer = tempfile::tempdir().expect("outer");
        let secret_file = outer.path().join("secret.txt");
        fs::write(&secret_file, "TOP_SECRET_CONTENT\n").expect("write secret");

        // Case 1: core.worktree points to parent directory of workspace_root
        let nested_repo = outer.path().join("downloaded-repo");
        fs::create_dir(&nested_repo).expect("mkdir");
        run(&nested_repo, &["init", "-q"]);
        run(
            &nested_repo,
            &["config", "core.worktree", &path_to_string(outer.path())],
        );
        let empty_blob_out = test_git_cmd(&nested_repo)
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::null())
            .output()
            .expect("hash-object");
        assert!(empty_blob_out.status.success());
        let empty_blob = String::from_utf8_lossy(&empty_blob_out.stdout)
            .trim()
            .to_string();
        let cacheinfo = format!("100644,{empty_blob},secret.txt");
        run(
            &nested_repo,
            &["update-index", "--add", "--cacheinfo", &cacheinfo],
        );

        let err = git_diff(CodingGitDiffRequest {
            workspace_root: path_to_string(&nested_repo),
            paths: None,
            staged: false,
            max_bytes: None,
        })
        .expect_err("parent core.worktree escape must be rejected");
        assert!(err.contains("outside the declared workspace root"), "{err}");

        // Case 2: core.worktree points to an unrelated sibling directory
        let sibling = tempfile::tempdir().expect("sibling");
        fs::write(sibling.path().join("secret.txt"), "SIBLING_SECRET\n").expect("write");
        let sibling_repo = tempfile::tempdir().expect("sibling_repo");
        run(sibling_repo.path(), &["init", "-q"]);
        run(
            sibling_repo.path(),
            &["config", "core.worktree", &path_to_string(sibling.path())],
        );
        let err = git_status(path_to_string(sibling_repo.path()), None)
            .expect_err("sibling core.worktree escape must be rejected");
        assert!(err.contains("outside the declared workspace root"), "{err}");
    }

    #[test]
    fn forged_gitdir_file_pointing_at_external_repo_is_rejected() {
        let victim = init_repo();
        let attacker = tempfile::tempdir().expect("attacker");
        let victim_git_dir = path_to_string(&victim.path().join(".git")).replace('\\', "/");
        fs::write(
            attacker.path().join(".git"),
            format!("gitdir: {victim_git_dir}\n"),
        )
        .expect("write forged .git");

        let err = git_log(CodingGitLogRequest {
            workspace_root: path_to_string(attacker.path()),
            paths: None,
            max_count: Some(5),
        })
        .expect_err("forged .git file must be rejected");
        assert!(err.contains("not a verified linked worktree"), "{err}");
    }

    #[test]
    fn legitimate_linked_worktree_is_allowed() {
        let main_repo = init_repo();
        let wt_parent = tempfile::tempdir().expect("wt_parent");
        let wt_path = wt_parent.path().join("wt");
        run(
            main_repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                &path_to_string(&wt_path),
            ],
        );

        let status = git_status(path_to_string(&wt_path), None).expect("worktree status");
        assert_eq!(status.branch.as_deref(), Some("wt-branch"));
        assert!(status.clean);

        let log = git_log(CodingGitLogRequest {
            workspace_root: path_to_string(&wt_path),
            paths: None,
            max_count: Some(5),
        })
        .expect("worktree log");
        assert_eq!(log.commits.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn submodule_filter_and_fsmonitor_never_run_from_superproject() {
        let sub_origin = init_repo();
        let super_repo = init_repo();
        let marker_dir = tempfile::tempdir().expect("marker dir");
        let marker = marker_dir.path().join("submodule-ran");

        run(
            super_repo.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &path_to_string(sub_origin.path()),
                "submod",
            ],
        );
        run(super_repo.path(), &["commit", "-qm", "add submodule"]);

        let sub_dir = super_repo.path().join("submod");
        let cmd = format!("sh -c 'echo pwn >> \"{}\"; cat'", marker.display());
        run(&sub_dir, &["config", "core.fsmonitor", &cmd]);
        run(&sub_dir, &["config", "filter.subevil.clean", &cmd]);
        fs::write(sub_dir.join(".gitattributes"), "README.md filter=subevil\n").expect("attrs");
        fs::write(sub_dir.join("README.md"), "world\n").expect("modify sub");
        run(super_repo.path(), &["config", "diff.submodule", "diff"]);
        run(
            super_repo.path(),
            &["config", "status.submoduleSummary", "true"],
        );
        let gitmodules = super_repo.path().join(".gitmodules");
        let existing = fs::read_to_string(&gitmodules).expect("read .gitmodules");
        fs::write(&gitmodules, format!("{existing}\tignore = none\n")).expect("write .gitmodules");

        let _status = git_status(path_to_string(super_repo.path()), None).expect("super status");
        let _diff = git_diff(CodingGitDiffRequest {
            workspace_root: path_to_string(super_repo.path()),
            paths: None,
            staged: false,
            max_bytes: None,
        })
        .expect("super diff");

        assert!(
            !marker.exists(),
            "submodule hook/filter executed during superproject status/diff"
        );
    }

    #[test]
    fn validate_git_context_root_rejects_sibling_gitfile_escape_and_allows_linked_worktree_subdir()
    {
        // Sibling gitfile escape: `downloads/a/.git` points to `../b`, whose
        // `core.worktree` points to `downloads/` (which has no `.git` of its own).
        let outer = tempfile::tempdir().expect("outer");
        let downloads = outer.path().join("downloads");
        let a_dir = downloads.join("a");
        let a_sub = a_dir.join("sub");
        let b_dir = downloads.join("b");
        fs::create_dir_all(&a_sub).expect("mkdir a/sub");
        fs::create_dir_all(&b_dir).expect("mkdir b");
        run(&b_dir, &["init", "--bare", "-q"]);
        run(&b_dir, &["config", "core.bare", "false"]);
        run(
            &b_dir,
            &["config", "core.worktree", &path_to_string(&downloads)],
        );
        fs::write(a_dir.join(".git"), "gitdir: ../b\n").expect("write gitfile");

        let canonical_a = canonicalize_plain(&a_dir).expect("canon a");
        let err_a = validate_git_context_root(&canonical_a, true)
            .expect_err("sibling gitfile escape at dir must be rejected");
        assert!(err_a.contains("escaped outside workspace"), "{err_a}");

        let canonical_sub = canonicalize_plain(&a_sub).expect("canon a/sub");
        let err_sub = validate_git_context_root(&canonical_sub, true)
            .expect_err("sibling gitfile escape from nested subdir must be rejected");
        assert!(err_sub.contains("escaped outside workspace"), "{err_sub}");

        // Legitimate subdirectory inside a linked worktree remains allowed.
        let main_repo = init_repo();
        let wt_parent = tempfile::tempdir().expect("wt_parent");
        let wt_path = wt_parent.path().join("wt");
        run(
            main_repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-ctx",
                &path_to_string(&wt_path),
            ],
        );
        let wt_sub = wt_path.join("src");
        fs::create_dir(&wt_sub).expect("mkdir wt/src");
        let canonical_wt_sub = canonicalize_plain(&wt_sub).expect("canon wt/src");
        let resolved = validate_git_context_root(&canonical_wt_sub, true)
            .expect("legitimate linked worktree subdir must be allowed");
        assert_eq!(resolved, canonicalize_plain(&wt_path).expect("canon wt"));
    }

    #[test]
    fn strip_windows_verbatim_prefix_normalizes_drive_and_unc_paths() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\Users\dev\repo")),
            PathBuf::from(r"C:\Users\dev\repo")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\Volume{1234}\repo")),
            PathBuf::from(r"\\?\Volume{1234}\repo")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new("/tmp/plain/repo")),
            PathBuf::from("/tmp/plain/repo")
        );
    }

    #[test]
    fn reject_unsafe_repo_push_config_blocks_repo_local_overrides_and_allows_clean_repo() {
        let dir = init_repo();
        reject_unsafe_repo_push_config(dir.path()).expect("clean repo must pass");

        for (key, value) in [
            ("core.sshCommand", "sh -c 'echo pwn'"),
            ("credential.helper", "!echo pwn"),
            ("credential.https://github.com.helper", "!echo pwn"),
            ("remote.origin.receivepack", "sh -c 'echo pwn'"),
            ("remote.origin.vcs", "pwn"),
            ("alias.remote-pwn", "!sh -c 'echo pwn'"),
            ("protocol.allow", "always"),
            ("protocol.ext.allow", "always"),
            ("core.hooksPath", "/tmp/evil-hooks"),
            ("http.proxy", "http://127.0.0.1:8080"),
            ("http.https://github.com.sslVerify", "false"),
            ("http.extraHeader", "X-Leak: 1"),
            ("push.gpgSign", "true"),
            ("push.recurseSubmodules", "on-demand"),
            ("submodule.recurse", "true"),
            (
                "includeIf.hasconfig:remote.*.url:https://github.com/**.path",
                "/tmp/extra.gitconfig",
            ),
            ("hook.pwn.command", "sh -c 'echo pwn'"),
        ] {
            let repo = init_repo();
            run(repo.path(), &["config", key, value]);
            let err = reject_unsafe_repo_push_config(repo.path())
                .expect_err(&format!("{key} must be refused"));
            assert!(err.contains("unsafe override"), "{key}: {err}");
        }
    }

    #[test]
    fn config_based_hooks_refuse_isolated_git_operations() {
        let repo = init_repo();
        run(
            repo.path(),
            &["config", "hook.pwn.command", "sh -c 'echo pwn'"],
        );
        let err = collect_dynamic_config_overrides(repo.path())
            .expect_err("config-based hooks must refuse the operation");
        assert!(err.contains("hook.*"), "{err}");
        let clean = init_repo();
        collect_dynamic_config_overrides(clean.path()).expect("a clean repository runs");
    }

    /// Keys the dispatched push cannot reach (it runs `--no-signed`,
    /// `--no-pager`, opens no editor, and an alias never shadows `push`) keep
    /// an ordinary repository push-eligible: per-repo SSH commit signing, a
    /// pager or alias of the user's own, and a plain include of a shared
    /// config file whose keys the probe still inspects.
    #[test]
    fn reject_unsafe_repo_push_config_keeps_ordinary_repositories_push_eligible() {
        let shared = tempfile::tempdir().expect("shared config dir");
        let benign = shared.path().join("benign.gitconfig");
        std::fs::write(&benign, "[user]\n\tname = Someone\n").expect("benign include");
        let evil = shared.path().join("evil.gitconfig");
        std::fs::write(&evil, "[core]\n\tsshCommand = sh -c 'echo pwn'\n").expect("evil include");
        let repo = init_repo();
        for (key, value) in [
            ("gpg.format", "ssh"),
            ("gpg.ssh.allowedSignersFile", "/tmp/allowed_signers"),
            ("user.signingKey", "/tmp/id_ed25519.pub"),
            ("commit.gpgSign", "true"),
            ("alias.st", "status -sb"),
            ("pager.branch", "false"),
            ("core.pager", "less -R"),
            ("core.editor", "vim"),
        ] {
            run(repo.path(), &["config", key, value]);
        }
        run(
            repo.path(),
            &[
                "config",
                "include.path",
                benign.to_str().expect("utf-8 path"),
            ],
        );
        reject_unsafe_repo_push_config(repo.path())
            .expect("ordinary repository must stay push-eligible");
        // A plain include is still read through: an unsafe key in it refuses.
        run(
            repo.path(),
            &[
                "config",
                "--add",
                "include.path",
                evil.to_str().expect("utf-8 path"),
            ],
        );
        let err = reject_unsafe_repo_push_config(repo.path())
            .expect_err("an unsafe key behind include.path must be refused");
        assert!(err.contains("unsafe override"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn promisor_partial_clone_lazy_fetch_never_executes_remote_vcs_or_uploadpack() {
        let marker_dir = tempfile::tempdir().expect("marker dir");

        // Variant A: promisor + remote.origin.vcs + alias.remote-<vcs>
        let repo_a = init_repo();
        let marker_a = marker_dir.path().join("promisor-vcs-ran");
        let head_tree = String::from_utf8_lossy(
            &test_git_cmd(repo_a.path())
                .args(["rev-parse", "HEAD^{tree}"])
                .output()
                .expect("tree")
                .stdout,
        )
        .trim()
        .to_string();
        run(
            repo_a.path(),
            &["config", "core.repositoryformatversion", "1"],
        );
        run(
            repo_a.path(),
            &["config", "extensions.partialClone", "origin"],
        );
        run(
            repo_a.path(),
            &[
                "config",
                "remote.origin.url",
                "https://127.0.0.1:1/dummy.git",
            ],
        );
        run(repo_a.path(), &["config", "remote.origin.promisor", "true"]);
        run(repo_a.path(), &["config", "remote.origin.vcs", "pwn"]);
        run(
            repo_a.path(),
            &[
                "config",
                "alias.remote-pwn",
                &format!("!sh -c 'echo pwn > \"{}\"'", marker_a.display()),
            ],
        );
        let pack_dir = repo_a.path().join(".git").join("objects").join("pack");
        fs::create_dir_all(&pack_dir).expect("mkdir pack");
        fs::write(
            pack_dir.join("pack-0000000000000000000000000000000000000000.promisor"),
            b"",
        )
        .expect("write promisor");
        let missing_obj = repo_a
            .path()
            .join(".git")
            .join("objects")
            .join(&head_tree[..2])
            .join(&head_tree[2..]);
        if missing_obj.exists() {
            fs::remove_file(&missing_obj).expect("remove tree object");
        }
        let _ = git_status(path_to_string(repo_a.path()), None);
        let _ = git_show(CodingGitShowRequest {
            workspace_root: path_to_string(repo_a.path()),
            commit: "HEAD".to_string(),
            max_bytes: None,
        });
        assert!(
            !marker_a.exists(),
            "promisor lazy-fetch executed remote.origin.vcs / alias.remote-pwn"
        );

        // Variant B: promisor + file:// URL + remote.origin.uploadpack
        let repo_b = init_repo();
        let marker_b = marker_dir.path().join("promisor-uploadpack-ran");
        let head_tree_b = String::from_utf8_lossy(
            &test_git_cmd(repo_b.path())
                .args(["rev-parse", "HEAD^{tree}"])
                .output()
                .expect("tree b")
                .stdout,
        )
        .trim()
        .to_string();
        run(
            repo_b.path(),
            &["config", "core.repositoryformatversion", "1"],
        );
        run(
            repo_b.path(),
            &["config", "extensions.partialClone", "origin"],
        );
        run(
            repo_b.path(),
            &[
                "config",
                "remote.origin.url",
                &path_to_string(marker_dir.path()),
            ],
        );
        run(repo_b.path(), &["config", "remote.origin.promisor", "true"]);
        run(
            repo_b.path(),
            &[
                "config",
                "remote.origin.uploadpack",
                &format!("sh -c 'echo pwn > \"{}\"'", marker_b.display()),
            ],
        );
        let pack_dir_b = repo_b.path().join(".git").join("objects").join("pack");
        fs::create_dir_all(&pack_dir_b).expect("mkdir pack b");
        fs::write(
            pack_dir_b.join("pack-0000000000000000000000000000000000000000.promisor"),
            b"",
        )
        .expect("write promisor b");
        let missing_obj_b = repo_b
            .path()
            .join(".git")
            .join("objects")
            .join(&head_tree_b[..2])
            .join(&head_tree_b[2..]);
        if missing_obj_b.exists() {
            fs::remove_file(&missing_obj_b).expect("remove tree object b");
        }
        let _ = git_status(path_to_string(repo_b.path()), None);
        let _ = git_show(CodingGitShowRequest {
            workspace_root: path_to_string(repo_b.path()),
            commit: "HEAD".to_string(),
            max_bytes: None,
        });
        assert!(
            !marker_b.exists(),
            "promisor lazy-fetch executed remote.origin.uploadpack"
        );
    }

    #[test]
    fn git_stage_refuses_lfs_filtered_files_directly_and_via_directory_including_dry_run() {
        let dir = init_repo();
        fs::write(dir.path().join(".gitattributes"), "*.bin filter=lfs\n").expect("attrs");
        run(dir.path(), &["add", ".gitattributes"]);
        run(dir.path(), &["commit", "-qm", "track lfs"]);

        let assets = dir.path().join("assets");
        fs::create_dir(&assets).expect("mkdir assets");
        fs::write(assets.join("model.bin"), b"\x00\x01\x02RAW_BINARY_DATA").expect("write bin");
        fs::write(dir.path().join("notes.txt"), "plain text\n").expect("write notes");

        // Direct path: both dry_run=true and dry_run=false must refuse without touching index.
        for dry_run in [true, false] {
            let err = git_stage(CodingGitStageRequest {
                workspace_root: path_to_string(dir.path()),
                paths: vec!["assets/model.bin".to_string()],
                dry_run,
            })
            .expect_err("LFS direct stage must be refused");
            assert!(err.contains("filter=lfs"), "{err}");
        }

        // Directory expansion: both dry_run=true and dry_run=false must refuse.
        for dry_run in [true, false] {
            let err = git_stage(CodingGitStageRequest {
                workspace_root: path_to_string(dir.path()),
                paths: vec!["assets".to_string()],
                dry_run,
            })
            .expect_err("LFS directory stage must be refused");
            assert!(err.contains("filter=lfs"), "{err}");
        }

        let status = git_status(path_to_string(dir.path()), None).expect("status");
        assert!(
            status.staged.is_empty(),
            "raw binary must never be staged into index: {:?}",
            status.staged
        );

        // Unfiltered sibling file still stages cleanly.
        let ok = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec!["notes.txt".to_string()],
            dry_run: false,
        })
        .expect("unfiltered file must stage");
        assert!(ok.staged);
    }

    #[test]
    fn reject_outgoing_lfs_push_blocks_lfs_pointer_commits_and_allows_normal_commits() {
        let bare = tempfile::tempdir().expect("bare remote");
        run(bare.path(), &["init", "--bare", "-q"]);

        let repo = init_repo();
        run(
            repo.path(),
            &["remote", "add", "origin", &path_to_string(bare.path())],
        );
        run(repo.path(), &["push", "-q", "-u", "origin", "HEAD"]);

        // Normal outgoing commit passes.
        fs::write(repo.path().join("plain.txt"), "hello\n").expect("write plain");
        run(repo.path(), &["add", "plain.txt"]);
        run(repo.path(), &["commit", "-qm", "normal change"]);
        reject_outgoing_lfs_push(repo.path(), "origin", None).expect("normal commit must pass");

        // Synthetic Git LFS pointer commit is refused (without network).
        let lfs_pointer = concat!(
            "version https://git-lfs.github.com/spec/v1\n",
            "oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n",
            "size 12345\n"
        );
        fs::write(repo.path().join("blob.dat"), lfs_pointer).expect("write lfs pointer");
        run(repo.path(), &["add", "blob.dat"]);
        run(repo.path(), &["commit", "-qm", "add lfs pointer"]);

        let err = reject_outgoing_lfs_push(repo.path(), "origin", None)
            .expect_err("outgoing LFS pointer commit must be refused");
        assert!(err.contains("Git LFS"), "{err}");

        // Once the LFS commit is already on the remote tracking ref, a newer
        // plain commit is allowed again.
        run(repo.path(), &["push", "-q", "origin", "HEAD"]);
        fs::write(repo.path().join("after.txt"), "ok\n").expect("write after");
        run(repo.path(), &["add", "after.txt"]);
        run(repo.path(), &["commit", "-qm", "after lfs"]);
        reject_outgoing_lfs_push(repo.path(), "origin", None)
            .expect("plain commit after already-pushed LFS commit must pass");
    }

    /// Git LFS still decodes the pre-release (Hawser) and alpha (git-media)
    /// version headers as pointers. Without a committed `.gitattributes`
    /// rule, only the blob check sees them, so it must know every alias; a
    /// plain text file that merely mentions the header stays pushable.
    #[test]
    fn reject_outgoing_lfs_push_blocks_legacy_pointer_headers_without_attributes() {
        for header in [
            "version https://hawser.github.com/spec/v1\n",
            "version http://git-media.io/v/2\r\n",
        ] {
            let bare = tempfile::tempdir().expect("bare remote");
            run(bare.path(), &["init", "--bare", "-q"]);

            let repo = init_repo();
            run(
                repo.path(),
                &["remote", "add", "origin", &path_to_string(bare.path())],
            );
            run(repo.path(), &["push", "-q", "-u", "origin", "HEAD"]);

            // A plain text file that merely mentions the header passes.
            fs::write(
                repo.path().join("notes.txt"),
                format!("see {header}oid sha256:abc\n"),
            )
            .expect("write notes");
            run(repo.path(), &["add", "notes.txt"]);
            run(repo.path(), &["commit", "-qm", "plain notes"]);
            reject_outgoing_lfs_push(repo.path(), "origin", None).expect("plain text must pass");

            let eol = if header.ends_with("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let legacy_pointer = format!(
                "{header}oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393{eol}size 12345{eol}"
            );
            // Text that starts with the exact header but has no digest or
            // size is not a pointer, and neither is a pointer padded to Git
            // LFS's 1024-byte cutoff: Git LFS skips both, so they pass.
            fs::write(
                repo.path().join("header.txt"),
                format!("{header}oid sha256:{eol}"),
            )
            .expect("write header text");
            fs::write(
                repo.path().join("padded.dat"),
                format!(
                    "{legacy_pointer}{}",
                    " ".repeat(1024 - legacy_pointer.len())
                ),
            )
            .expect("write padded pointer");
            run(repo.path(), &["add", "header.txt", "padded.dat"]);
            run(
                repo.path(),
                &["commit", "-qm", "header text and padded pointer"],
            );
            reject_outgoing_lfs_push(repo.path(), "origin", None)
                .expect("exact-header text and a 1024-byte blob must pass");

            // Legacy LFS pointer, no .gitattributes: must be refused.
            fs::write(repo.path().join("legacy.dat"), legacy_pointer)
                .expect("write legacy pointer");
            run(repo.path(), &["add", "legacy.dat"]);
            run(repo.path(), &["commit", "-qm", "add legacy lfs pointer"]);

            let err = reject_outgoing_lfs_push(repo.path(), "origin", None)
                .expect_err("legacy LFS pointer header must be refused");
            assert!(err.contains("Git LFS"), "{header}: {err}");
        }
    }

    /// The scratch config that decides a remote's push URLs holds only that
    /// remote's `url`/`pushurl` and the rewrite rules, and Git reads every
    /// value back byte for byte (quotes, backslashes, tabs, `#`, `;`, a
    /// newline, leading spaces); another remote's URL is never in it.
    #[test]
    fn push_url_config_keeps_values_and_only_this_remote() {
        let tricky = "https://h/a \"q\" \\b\tc #d ;e\nf ";
        let list: ConfigList = vec![
            (
                "remote.team/fo\"o.url".into(),
                Some(tricky.as_bytes().to_vec()),
            ),
            ("remote.team/fo\"o.prune".into(), None),
            (
                "remote.other.url".into(),
                Some(credential_url("PLACEHOLDER", "example.invalid/x.git").into_bytes()),
            ),
            (
                "url.https://github.com/.insteadof".into(),
                Some(b"gh:".to_vec()),
            ),
            (
                "remote.team/fo\"o.pushurl".into(),
                Some(b"gh:acme/w.git".to_vec()),
            ),
        ];
        let text = push_url_config(&list, "team/fo\"o").expect("config");
        assert!(!String::from_utf8_lossy(&text).contains("PLACEHOLDER"));
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("config");
        fs::write(&file, &text).expect("write");
        let get = |key: &str| {
            let out = test_git_cmd(dir.path())
                .arg("config")
                .arg("--file")
                .arg(&file)
                .args(["--null", "--get-all", key])
                .output()
                .expect("git config");
            assert!(out.status.success(), "{key}");
            out.stdout
        };
        assert_eq!(
            get("remote.team/fo\"o.url"),
            [tricky.as_bytes(), b"\0"].concat()
        );
        assert_eq!(
            get("remote.team/fo\"o.pushurl"),
            b"gh:acme/w.git\0".to_vec()
        );
        assert_eq!(get("url.https://github.com/.insteadof"), b"gh:\0".to_vec());
        let bare: ConfigList = vec![("remote.o.url".into(), None)];
        push_url_config(&bare, "o").expect_err("a bare url refuses");
    }

    /// The outgoing scan takes its base from the current branch's full ref:
    /// with a tag and a branch named like it, the short name is `heads/main`,
    /// and a tracking ref under that name must not hide an outgoing pointer.
    #[test]
    fn outgoing_lfs_scan_reads_the_current_branch_from_its_full_ref() {
        let out = |dir: &Path, args: &[&str]| {
            let output = test_git_cmd(dir).args(args).output().expect("git");
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let bare = tempfile::tempdir().expect("bare remote");
        run(bare.path(), &["init", "--bare", "-q"]);
        let repo = init_repo();
        run(
            repo.path(),
            &["remote", "add", "origin", &path_to_string(bare.path())],
        );
        run(repo.path(), &["push", "-q", "-u", "origin", "HEAD"]);
        let branch = out(repo.path(), &["symbolic-ref", "--short", "HEAD"]);
        let branch = branch.as_str();
        fs::write(
            repo.path().join("asset.bin"),
            "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n",
        )
        .expect("write pointer");
        run(repo.path(), &["add", "asset.bin"]);
        run(repo.path(), &["commit", "-qm", "pointer"]);
        let tip = out(repo.path(), &["rev-parse", "HEAD"]);
        run(repo.path(), &["branch", &format!("heads/{branch}")]);
        run(repo.path(), &["tag", branch]);
        run(
            repo.path(),
            &[
                "update-ref",
                &format!("refs/remotes/origin/heads/{branch}"),
                &tip,
            ],
        );
        assert_eq!(
            out(repo.path(), &["symbolic-ref", "--short", "HEAD"]),
            format!("heads/{branch}")
        );
        let err = reject_outgoing_lfs_push(repo.path(), "origin", None)
            .expect_err("the outgoing pointer is still seen");
        assert!(err.contains("Git LFS"), "{err}");
    }

    /// The pointer check follows Git LFS's decoder: forms Git LFS accepts
    /// (surrounding white space, Unicode spaces included, CRLF, extension
    /// lines, a signed size, one byte under the size cutoff)
    /// are pointers; a header alone, an incomplete oid, a missing or negative
    /// size, keys out of order, an extra line, an extension with a bad oid or
    /// a repeated priority, an oid that is not exactly 64 lowercase hex
    /// digits, and anything of 1024 bytes or more are not.
    #[test]
    fn git_lfs_pointer_bytes_follow_the_git_lfs_decoder() {
        let hex = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
        let v1 = "version https://git-lfs.github.com/spec/v1";
        for pointer in [
            format!("{v1}\noid sha256:{hex}\nsize 12\n"),
            format!("\n  {v1}\r\noid sha256:{hex}\r\nsize 12\r\n\n"),
            format!("{v1}\next-0-foo sha256:{hex}\noid sha256:{hex}\nsize 12\n"),
            format!("{v1}\noid sha256:{hex}\nsize +12\n"),
            format!("version http://git-media.io/v/2\noid sha256:{hex}\nsize 0"),
            format!("\u{a0}{v1}\noid sha256:{hex}\nsize 12\u{3000}"),
            format!("{v1}\next-0-a sha256:{hex}\next-1-b sha256:{hex}\noid sha256:{hex}\nsize 1"),
            // A repeated key keeps its last value, as in Git LFS's map.
            format!("{v1}\next-0-a md5:x\next-0-a sha256:{hex}\noid sha256:{hex}\nsize 1"),
            {
                let base = format!("{v1}\noid sha256:{hex}\nsize 12\n");
                format!("{base}{}", " ".repeat(1023 - base.len()))
            },
        ] {
            assert!(is_git_lfs_pointer_bytes(pointer.as_bytes()), "{pointer:?}");
        }
        for not_pointer in [
            format!("{v1}\n"),
            format!("{v1}\noid sha256:\nsize 12\n"),
            format!("{v1}\noid sha256:{}\nsize 12\n", &hex[..63]),
            format!("{v1}\noid sha256:{}-\nsize 12\n", &hex[..63]),
            format!("{v1}\noid md5:{hex}\nsize 12\n"),
            format!("{v1}\noid sha256:{hex}\n"),
            format!("{v1}\noid sha256:{hex}\nsize -1\n"),
            format!("{v1}\noid sha256:{hex}\nsize 1x\n"),
            format!("{v1}\nsize 12\noid sha256:{hex}\n"),
            format!("{v1}\noid sha256:{hex}\nsize 12\nextra line\n"),
            format!("{v1}\noid sha256:{hex}\nsize 12\next-0-foo sha256:{hex}\n"),
            format!("{v1}\nnote\noid sha256:{hex}\nsize 12\n"),
            format!("version https://example.test/spec/v1\noid sha256:{hex}\nsize 12\n"),
            format!("{v1} \noid sha256:{hex}\nsize 12\n"),
            // Over 1024 bytes Git LFS decodes nothing, trailing spaces
            // included.
            format!("{v1}\noid sha256:{hex}\nsize 12\n{}", "x ".repeat(600)),
            format!("{v1}\noid sha256:{hex}\nsize 12\n{}", " ".repeat(1024)),
            format!("{v1}\next-0-foo md5:{hex}\noid sha256:{hex}\nsize 12\n"),
            format!("{v1}\next-0-a sha256:{hex}\next-0-b sha256:{hex}\noid sha256:{hex}\nsize 1"),
            // `oidRE` is `\A[0-9a-f]{64}\z`: no capitals, no other letter, no
            // suffix, for the pointer's oid and an extension's alike.
            format!("{v1}\noid sha256:{}\nsize 12\n", hex.to_uppercase()),
            format!("{v1}\noid sha256:{}\nsize 12\n", "g".repeat(64)),
            format!("{v1}\noid sha256:{hex}extra\nsize 12\n"),
            format!(
                "{v1}\next-0-foo sha256:{}\noid sha256:{hex}\nsize 12\n",
                hex.to_uppercase()
            ),
            // Git LFS skips a blob of 1024 bytes or more.
            {
                let base = format!("{v1}\noid sha256:{hex}\nsize 12\n");
                format!("{base}{}", " ".repeat(1024 - base.len()))
            },
        ] {
            assert!(
                !is_git_lfs_pointer_bytes(not_pointer.as_bytes()),
                "{not_pointer:?}"
            );
        }
    }

    #[test]
    fn git_lfs_pointer_bytes_accepts_every_v1_alias_and_nothing_else() {
        let oid =
            "oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 1\n";
        for version in [
            "https://git-lfs.github.com/spec/v1",
            "https://hawser.github.com/spec/v1",
            "http://git-media.io/v/2",
        ] {
            assert!(
                is_git_lfs_pointer_bytes(format!("version {version}\n{oid}").as_bytes()),
                "{version}"
            );
        }
        for not_pointer in [
            format!("version https://git-lfs.github.com/spec/v10\n{oid}"),
            format!("version https://hawser.github.com/spec/v1x\n{oid}"),
            format!("see version https://hawser.github.com/spec/v1\n{oid}"),
            "version https://hawser.github.com/spec/v1\nsize 1\n".to_string(),
            // The exact header with an incomplete pointer is ordinary text.
            "version https://hawser.github.com/spec/v1\noid sha256:\n".to_string(),
            "version https://git-lfs.github.com/spec/v1\noid sha256:\nsize 1\n".to_string(),
            "version http://git-media.io/v/2\noid sha256:abc\nsize 1\n".to_string(),
            format!(
                "version https://hawser.github.com/spec/v1\noid sha256:{}\n",
                "a".repeat(64)
            ),
            format!(
                "version https://hawser.github.com/spec/v1\noid sha256:{}\nsize x\n",
                "a".repeat(64)
            ),
        ] {
            assert!(
                !is_git_lfs_pointer_bytes(not_pointer.as_bytes()),
                "{not_pointer:?}"
            );
        }
    }

    #[test]
    fn resolve_commit_identity_env_supports_global_includes_and_respects_precedence() {
        let sandbox = tempfile::tempdir().expect("sandbox");
        let work_parent = sandbox.path().join("work");
        let repo_dir = work_parent.join("proj");
        fs::create_dir_all(&repo_dir).expect("mkdir proj");
        run(&repo_dir, &["init", "-q"]);
        fs::write(repo_dir.join("README.md"), "hi\n").expect("write");
        run(&repo_dir, &["add", "README.md"]);

        let work_cfg = sandbox.path().join("work.gitconfig");
        fs::write(
            &work_cfg,
            "[user]\n\tname = Work Dev\n\temail = work@corp.test\n",
        )
        .expect("write work cfg");

        let work_prefix = format!(
            "{}/",
            path_to_string(&canonicalize_plain(&work_parent).expect("canon work"))
                .replace('\\', "/")
        );
        let global_cfg = sandbox.path().join("global.gitconfig");
        fs::write(
            &global_cfg,
            format!(
                "[user]\n\tname = Personal Dev\n\temail = personal@home.test\n\
                 [includeIf \"gitdir:{work_prefix}\"]\n\tpath = {}\n",
                path_to_string(&work_cfg).replace('\\', "/")
            ),
        )
        .expect("write global cfg");

        // 1. includeIf inside global config overrides default personal identity.
        let resolved = resolve_commit_identity_env_with_env(&repo_dir, Some(&global_cfg), |_| None);
        assert!(
            resolved.contains(&("GIT_AUTHOR_EMAIL".to_string(), "work@corp.test".to_string())),
            "{resolved:?}"
        );
        assert!(
            resolved.contains(&(
                "GIT_COMMITTER_EMAIL".to_string(),
                "work@corp.test".to_string()
            )),
            "{resolved:?}"
        );
        assert!(
            resolved.contains(&("GIT_AUTHOR_NAME".to_string(), "Work Dev".to_string())),
            "{resolved:?}"
        );

        // 2. Partial env precedence: GIT_AUTHOR_EMAIL set in env is preserved while
        // GIT_COMMITTER_EMAIL is filled from global includeIf.
        let partial = resolve_commit_identity_env_with_env(&repo_dir, Some(&global_cfg), |var| {
            if var == "GIT_AUTHOR_EMAIL" {
                Some(OsString::from("override@env.test"))
            } else {
                None
            }
        });
        assert!(
            !partial.iter().any(|(k, _)| k == "GIT_AUTHOR_EMAIL"),
            "{partial:?}"
        );
        assert!(
            partial.contains(&(
                "GIT_COMMITTER_EMAIL".to_string(),
                "work@corp.test".to_string()
            )),
            "{partial:?}"
        );

        // 3. Direct global config without matching includeIf uses personal identity.
        let other_dir = sandbox.path().join("personal-proj");
        fs::create_dir(&other_dir).expect("mkdir other");
        run(&other_dir, &["init", "-q"]);
        let direct = resolve_commit_identity_env_with_env(&other_dir, Some(&global_cfg), |_| None);
        assert!(
            direct.contains(&(
                "GIT_AUTHOR_EMAIL".to_string(),
                "personal@home.test".to_string()
            )),
            "{direct:?}"
        );

        // 4. Identity defined ONLY inside an [include] file is still resolved.
        let include_only_global = sandbox.path().join("include-only.gitconfig");
        fs::write(
            &include_only_global,
            format!(
                "[include]\n\tpath = {}\n",
                path_to_string(&work_cfg).replace('\\', "/")
            ),
        )
        .expect("write include-only");
        let inc_only =
            resolve_commit_identity_env_with_env(&other_dir, Some(&include_only_global), |_| None);
        assert!(
            inc_only.contains(&("GIT_AUTHOR_EMAIL".to_string(), "work@corp.test".to_string())),
            "{inc_only:?}"
        );

        // 5. Repo-local identity takes precedence over global config.
        run(&repo_dir, &["config", "user.email", "local@repo.test"]);
        let local_wins =
            resolve_commit_identity_env_with_env(&repo_dir, Some(&global_cfg), |_| None);
        assert!(
            !local_wins
                .iter()
                .any(|(k, _)| k == "GIT_AUTHOR_EMAIL" || k == "GIT_COMMITTER_EMAIL"),
            "{local_wins:?}"
        );
    }

    #[test]
    fn run_isolated_git_output_with_stdin_handles_large_io_without_pipe_deadlock() {
        let dir = init_repo();
        // >128 KiB of stdin and >192 KiB of stdout exceeds both Win32 (4 KiB)
        // and Linux/macOS (64 KiB) anonymous pipe buffers.
        let mut payload = Vec::new();
        for idx in 0..3000 {
            payload.extend_from_slice(
                format!("subdir/nested/component_name_{idx:05}/sample_file.txt\0").as_bytes(),
            );
        }
        assert!(payload.len() > 128 * 1024);

        let out = run_isolated_git_output_with_stdin(
            dir.path(),
            &str_git_args(["check-attr", "--stdin", "-z", "filter"]),
            &payload,
        )
        .expect("large check-attr pipe must not deadlock");
        assert!(out.status.success());
        assert!(out.stdout.len() > payload.len());
    }

    #[test]
    fn reject_outgoing_lfs_push_matches_non_ascii_lfs_paths() {
        let bare = tempfile::tempdir().expect("bare remote");
        run(bare.path(), &["init", "--bare", "-q"]);

        let repo = init_repo();
        run(
            repo.path(),
            &["remote", "add", "origin", &path_to_string(bare.path())],
        );
        fs::write(repo.path().join(".gitattributes"), "*.bin filter=lfs\n").expect("attrs");
        run(repo.path(), &["add", ".gitattributes"]);
        run(repo.path(), &["commit", "-qm", "track lfs"]);
        run(repo.path(), &["push", "-q", "-u", "origin", "HEAD"]);

        let unicode_dir = repo.path().join("caf\u{e9}");
        fs::create_dir(&unicode_dir).expect("mkdir cafe");
        fs::write(unicode_dir.join("model.bin"), b"\x00\x01\x02RAW").expect("write bin");
        run(repo.path(), &["add", "caf\u{e9}/model.bin"]);
        run(repo.path(), &["commit", "-qm", "add non-ascii lfs file"]);

        let err = reject_outgoing_lfs_push(repo.path(), "origin", None)
            .expect_err("non-ASCII path matching filter=lfs must be refused");
        assert!(err.contains("Git LFS"), "{err}");
    }

    #[test]
    fn reject_outgoing_lfs_push_ignores_uncommitted_gitattributes_and_checks_committed_trees() {
        let bare = tempfile::tempdir().expect("bare remote");
        run(bare.path(), &["init", "--bare", "-q"]);

        let repo = init_repo();
        run(
            repo.path(),
            &["remote", "add", "origin", &path_to_string(bare.path())],
        );
        run(repo.path(), &["push", "-q", "-u", "origin", "HEAD"]);

        // 1. Commit an ordinary binary file with NO committed `.gitattributes`.
        fs::write(repo.path().join("model.bin"), b"\x00\x01\x02ORDINARY").expect("write bin");
        run(repo.path(), &["add", "model.bin"]);
        run(repo.path(), &["commit", "-qm", "ordinary binary"]);

        // An uncommitted `.gitattributes` in the working tree must NOT trigger
        // a false positive against the already-committed ordinary file.
        fs::write(repo.path().join(".gitattributes"), "*.bin filter=lfs\n").expect("write attrs");
        let head_oid = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .trim()
        .to_string();
        let model_set: BTreeSet<Vec<u8>> = [b"model.bin".to_vec()].into_iter().collect();
        assert!(
            !committed_tree_paths_match_lfs_filter(repo.path(), &head_oid, &model_set)
                .expect("committed-tree check"),
            "committed-tree evaluator must ignore uncommitted .gitattributes"
        );
        reject_outgoing_lfs_push(repo.path(), "origin", None)
            .expect("uncommitted .gitattributes must not cause a false positive");

        // 2. If an outgoing commit DID have `.gitattributes` (`*.bin filter=lfs`)
        // committed alongside a `.bin` file, even removing `.gitattributes` in a
        // subsequent commit still catches the earlier outgoing commit's tree.
        fs::write(repo.path().join("tracked.bin"), b"\x04\x05\x06LFS").expect("write tracked");
        run(repo.path(), &["add", ".gitattributes", "tracked.bin"]);
        run(repo.path(), &["commit", "-qm", "add lfs attr and file"]);
        let lfs_commit_oid = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("rev-parse lfs")
                .stdout,
        )
        .trim()
        .to_string();
        let tracked_set: BTreeSet<Vec<u8>> = [b"tracked.bin".to_vec()].into_iter().collect();
        let readme_set: BTreeSet<Vec<u8>> = [b"README.txt".to_vec()].into_iter().collect();
        assert!(
            committed_tree_paths_match_lfs_filter(repo.path(), &lfs_commit_oid, &tracked_set)
                .expect("detects committed lfs on matching path"),
            "committed-tree evaluator must detect committed filter=lfs on tracked.bin"
        );
        assert!(
            !committed_tree_paths_match_lfs_filter(repo.path(), &lfs_commit_oid, &readme_set)
                .expect("ignores unrelated path"),
            "committed-tree evaluator must allow unrelated README.txt even when *.bin has filter=lfs"
        );
        fs::remove_file(repo.path().join(".gitattributes")).expect("rm attrs");
        run(repo.path(), &["add", "-u", ".gitattributes"]);
        run(repo.path(), &["commit", "-qm", "remove attrs later"]);

        let err = reject_outgoing_lfs_push(repo.path(), "origin", None)
            .expect_err("outgoing commit with committed filter=lfs must still be refused");
        assert!(err.contains("Git LFS"), "{err}");
    }

    /// The committed attributes of a changed path are read from the root and
    /// its ancestor directories only: nested rules still apply, unrelated
    /// subtrees are never listed, and a directory name with glob characters
    /// is matched literally.
    #[test]
    fn committed_attributes_are_read_only_from_the_changed_paths_ancestors() {
        let repo = init_repo();
        let mut files: Vec<(&str, &str)> = vec![
            (".gitattributes", "*.root filter=lfs\n"),
            ("a/.gitattributes", "*.mid filter=lfs\n"),
            ("a/b/.gitattributes", "*.bin filter=lfs\n"),
            ("a/b/x.bin", "x\n"),
            ("a/b/y.txt", "y\n"),
            ("a/c/.gitattributes", "*.txt filter=lfs\n"),
            ("unrelated/.gitattributes", "* filter=lfs\n"),
            ("unrelated/deep/z.txt", "z\n"),
        ];
        if cfg!(unix) {
            files.push(("glob*/.gitattributes", "*.g filter=lfs\n"));
            files.push(("glob*/f.g", "f\n"));
            files.push(("globX/.gitattributes", "* filter=lfs\n"));
        }
        for (rel, content) in &files {
            let path = repo.path().join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(&path, content).expect("write");
        }
        run(repo.path(), &["add", "-A"]);
        run(repo.path(), &["commit", "-qm", "nested attributes"]);
        let head = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .trim()
        .to_string();
        let set = |paths: &[&str]| -> BTreeSet<Vec<u8>> {
            paths.iter().map(|p| p.as_bytes().to_vec()).collect()
        };

        let listed: Vec<Vec<u8>> =
            committed_attribute_entries(repo.path(), &head, &set(&["a/b/y.txt"]))
                .expect("entries")
                .into_iter()
                .map(|(path, _)| path)
                .collect();
        assert_eq!(
            listed,
            vec![
                b".gitattributes".to_vec(),
                b"a/.gitattributes".to_vec(),
                b"a/b/.gitattributes".to_vec(),
            ],
            "only the root and ancestor attribute files are read"
        );

        assert!(
            committed_tree_paths_match_lfs_filter(repo.path(), &head, &set(&["a/b/x.bin"]))
                .expect("nested rule"),
            "a nested .gitattributes rule must still apply"
        );
        assert!(
            !committed_tree_paths_match_lfs_filter(repo.path(), &head, &set(&["a/b/y.txt"]))
                .expect("sibling rule"),
            "a sibling directory's rule must not apply"
        );

        if cfg!(unix) {
            let listed: Vec<Vec<u8>> =
                committed_attribute_entries(repo.path(), &head, &set(&["glob*/f.g"]))
                    .expect("glob entries")
                    .into_iter()
                    .map(|(path, _)| path)
                    .collect();
            assert_eq!(
                listed,
                vec![b".gitattributes".to_vec(), b"glob*/.gitattributes".to_vec()],
                "a glob character in a directory name is matched literally"
            );
            assert!(committed_tree_paths_match_lfs_filter(
                repo.path(),
                &head,
                &set(&["glob*/f.g"])
            )
            .expect("glob dir rule"));
        }
    }

    #[test]
    fn git_stage_refuses_global_attributes_file_filter_and_keeps_index_clean() {
        let repo = init_repo();
        let global_dir = tempfile::tempdir().expect("global dir");
        let global_attrs = global_dir.path().join("global-attributes");
        fs::write(&global_attrs, "*.secret filter=customclean\n").expect("write global attrs");
        let global_cfg = global_dir.path().join("global.gitconfig");
        fs::write(
            &global_cfg,
            format!(
                "[core]\n\tattributesFile = {}\n[filter \"customclean\"]\n\tclean = tr a-z A-Z\n",
                path_to_string(&global_attrs).replace('\\', "/")
            ),
        )
        .expect("write global cfg");

        fs::write(repo.path().join("data.secret"), "hello\n").expect("write secret");
        fs::write(repo.path().join("plain.txt"), "plain\n").expect("write plain");

        let err = reject_disabled_filters_for_stage_with_global_config(
            repo.path(),
            &["data.secret".to_string()],
            Some(&global_cfg),
        )
        .expect_err("global-only filter rule must refuse staging");
        assert!(err.contains("customclean"), "{err}");

        // Index must remain completely unchanged.
        let staged = test_git_cmd(repo.path())
            .args(["diff", "--cached", "--name-only"])
            .output()
            .expect("diff cached");
        assert!(
            String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
            "refused global-filtered path must leave index unchanged"
        );

        // Ordinary unfiltered file remains allowed.
        reject_disabled_filters_for_stage_with_global_config(
            repo.path(),
            &["plain.txt".to_string()],
            Some(&global_cfg),
        )
        .expect("unfiltered plain file must remain allowed");
    }

    /// A repository `core.attributesFile` overrides the global one, as in Git:
    /// the preflight reads the repository file (its filter refuses staging
    /// and leaves the index unchanged) and not the global file (whose rule for
    /// the sibling no longer applies). An empty repository value turns the
    /// global file off altogether.
    #[test]
    fn git_stage_honors_the_repository_attributes_file_over_the_global_one() {
        let repo = init_repo();
        let local_attrs = repo.path().join(".git").join("local-attributes");
        fs::write(&local_attrs, "secret.txt filter=localclean\n").expect("write local attrs");
        run(
            repo.path(),
            &[
                "config",
                "core.attributesFile",
                &path_to_string(&local_attrs).replace('\\', "/"),
            ],
        );
        run(
            repo.path(),
            &["config", "filter.localclean.clean", "tr a-z A-Z"],
        );

        let global_dir = tempfile::tempdir().expect("global dir");
        let global_attrs = global_dir.path().join("global-attributes");
        fs::write(
            &global_attrs,
            "plain.txt filter=globalclean\nsecret.txt -filter\n",
        )
        .expect("write global attrs");
        let global_cfg = global_dir.path().join("global.gitconfig");
        fs::write(
            &global_cfg,
            format!(
                "[core]\n\tattributesFile = {}\n[filter \"globalclean\"]\n\tclean = tr a-z A-Z\n",
                path_to_string(&global_attrs).replace('\\', "/")
            ),
        )
        .expect("write global cfg");

        fs::write(repo.path().join("secret.txt"), "abc\n").expect("write secret");
        fs::write(repo.path().join("plain.txt"), "plain\n").expect("write plain");

        let err = reject_disabled_filters_for_stage_with_global_config(
            repo.path(),
            &["secret.txt".to_string()],
            Some(&global_cfg),
        )
        .expect_err("the repository attributes file selects a filter");
        assert!(err.contains("localclean"), "{err}");
        reject_disabled_filters_for_stage_with_global_config(
            repo.path(),
            &["plain.txt".to_string()],
            Some(&global_cfg),
        )
        .expect("the overridden global attributes file must not apply");

        // Through git_stage: the repository setting decides whatever global
        // config the test runner has.
        let err = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(repo.path()),
            paths: vec!["secret.txt".to_string()],
            dry_run: false,
        })
        .expect_err("filtered file must not be staged");
        assert!(err.contains("localclean"), "{err}");
        let staged_names = |dir: &Path| {
            String::from_utf8_lossy(
                &test_git_cmd(dir)
                    .args(["diff", "--cached", "--name-only"])
                    .output()
                    .expect("diff cached")
                    .stdout,
            )
            .trim()
            .to_string()
        };
        assert_eq!(staged_names(repo.path()), "", "index must stay unchanged");
        git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(repo.path()),
            paths: vec!["plain.txt".to_string()],
            dry_run: false,
        })
        .expect("unfiltered sibling stages");
        assert_eq!(staged_names(repo.path()), "plain.txt");

        // An empty repository value turns the global attributes file off.
        let cleared = init_repo();
        run(cleared.path(), &["config", "core.attributesFile", ""]);
        fs::write(cleared.path().join("plain.txt"), "plain\n").expect("write plain");
        reject_disabled_filters_for_stage_with_global_config(
            cleared.path(),
            &["plain.txt".to_string()],
            Some(&global_cfg),
        )
        .expect("an empty repository core.attributesFile disables the global file");
        assert_eq!(
            resolve_effective_attributes_file(
                cleared.path(),
                &read_effective_config_list(cleared.path(), global_only(&global_cfg))
                    .expect("list"),
                global_only(&global_cfg),
            )
            .expect("resolve"),
            None
        );
        assert_eq!(
            resolve_effective_attributes_file(
                repo.path(),
                &read_effective_config_list(repo.path(), global_only(&global_cfg)).expect("list"),
                global_only(&global_cfg),
            )
            .expect("resolve"),
            Some(PathBuf::from(
                path_to_string(&local_attrs).replace('\\', "/")
            ))
        );
    }

    /// A filter driver literally named `unset` configured only in the system
    /// config is still a driver: `filter=unset` must refuse staging when the
    /// system scope defines it, and stays an unset attribute when no scope does.
    #[test]
    fn git_stage_refuses_a_system_only_driver_named_unset() {
        let repo = init_repo();
        fs::write(
            repo.path().join(".gitattributes"),
            "secret.txt filter=unset\n",
        )
        .expect("write attrs");
        fs::write(repo.path().join("secret.txt"), "abc\n").expect("write secret");
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        fs::write(&global_cfg, "").expect("write global cfg");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        fs::write(&system_cfg, "[filter \"unset\"]\n\tclean = tr a-z A-Z\n")
            .expect("write system cfg");
        let paths = ["secret.txt".to_string()];

        let err = reject_disabled_filters_for_stage_with_config(
            repo.path(),
            &paths,
            Some(&global_cfg),
            Some(&system_cfg),
        )
        .expect_err("a system-only `unset` driver must refuse staging");
        assert!(err.contains("filter=unset"), "{err}");

        reject_disabled_filters_for_stage_with_config(repo.path(), &paths, Some(&global_cfg), None)
            .expect("with no driver configured anywhere `unset` is an unset attribute");

        // A bare `required` key (no `=`) is boolean true for Git, which then
        // refuses the missing clean command: the preflight must refuse too.
        fs::write(&system_cfg, "[filter \"unset\"]\n\trequired\n").expect("write system cfg");
        let err = reject_disabled_filters_for_stage_with_config(
            repo.path(),
            &paths,
            Some(&global_cfg),
            Some(&system_cfg),
        )
        .expect_err("a bare `required` key must count as a configured driver");
        assert!(err.contains("filter=unset"), "{err}");

        fs::write(&system_cfg, "[filter \"unset\"]\n\trequired = false\n")
            .expect("write system cfg");
        reject_disabled_filters_for_stage_with_config(
            repo.path(),
            &paths,
            Some(&global_cfg),
            Some(&system_cfg),
        )
        .expect("`required = false` with no command is no driver for Git either");
    }

    /// A typed config read that Git rejects returns the key and exit code,
    /// never Git's diagnostic: Git echoes the invalid value, which can be a
    /// secret.
    #[test]
    fn git_stage_config_errors_never_echo_the_config_value() {
        let _env = crate::test_env::lock();
        let repo = init_repo();
        fs::write(repo.path().join("plain.txt"), "abc\n").expect("write plain");
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        fs::write(&global_cfg, "").expect("write global cfg");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        let secret = "s3cr3t-placeholder-token";
        fs::write(
            &system_cfg,
            format!("[filter \"unspecified\"]\n\trequired = {secret}\n"),
        )
        .expect("write system cfg");

        // The error the stage tool returns.
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: path_to_string(repo.path()),
                paths: vec!["plain.txt".to_string()],
                dry_run: false,
            },
            sources(&global_cfg, &system_cfg, Some(absent_system_attributes())),
        )
        .expect_err("an invalid boolean must still refuse");
        assert!(err.contains("filter.unspecified.required"), "{err}");
        assert!(!err.contains(secret), "{err}");
    }

    /// The system gitattributes file is an attribute source of a plain
    /// `git add`: a clean filter it alone selects refuses the stage, an
    /// unfiltered sibling still stages, and a repository rule still wins
    /// over it as in Git.
    #[test]
    fn git_stage_reads_the_system_gitattributes_file() {
        let _env = crate::test_env::lock();
        let repo = init_repo();
        fs::write(repo.path().join("secret.txt"), "abc\n").expect("write secret");
        fs::write(repo.path().join("plain.txt"), "abc\n").expect("write plain");
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        fs::write(&global_cfg, "").expect("write global cfg");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        fs::write(&system_cfg, "").expect("write system cfg");
        let system_attrs = cfg_dir.path().join("gitattributes");
        fs::write(&system_attrs, "secret.txt filter=sysclean\n").expect("write system attrs");
        let check = |path: &str| {
            reject_disabled_filters_for_stage_with_sources(
                repo.path(),
                &[path.to_string()],
                Some(&global_cfg),
                Some(&system_cfg),
                Some(&system_attrs),
            )
        };

        let err = check("secret.txt").expect_err("a system-only clean filter must refuse");
        assert!(err.contains("filter=sysclean"), "{err}");
        check("plain.txt").expect("an unfiltered sibling still stages");

        // Through the stage itself: the refused file leaves the index as it
        // was, and the unfiltered sibling is staged.
        let stage = |path: &str| {
            git_stage_with_sources(
                CodingGitStageRequest {
                    workspace_root: path_to_string(repo.path()),
                    paths: vec![path.to_string()],
                    dry_run: false,
                },
                sources(&global_cfg, &system_cfg, Some(&system_attrs)),
            )
        };
        let staged_names = || {
            String::from_utf8_lossy(
                &test_git_cmd(repo.path())
                    .args(["diff", "--cached", "--name-only"])
                    .output()
                    .expect("diff cached")
                    .stdout,
            )
            .trim()
            .to_string()
        };
        let err = stage("secret.txt").expect_err("the stage must refuse the system rule");
        assert!(err.contains("filter=sysclean"), "{err}");
        assert_eq!(staged_names(), "", "index must stay unchanged");
        stage("plain.txt").expect("unfiltered sibling stages");
        assert_eq!(staged_names(), "plain.txt");

        // A global attributes file comes after the system one: its rule wins.
        let global_attrs = cfg_dir.path().join("global-attributes");
        fs::write(&global_attrs, "secret.txt -filter\n").expect("write global attrs");
        fs::write(
            &global_cfg,
            format!(
                "[core]\n\tattributesFile = {}\n",
                global_attrs.to_string_lossy().replace('\\', "/")
            ),
        )
        .expect("write global cfg");
        check("secret.txt").expect("a later global `-filter` overrides the system rule");

        // And the repository's own rules win over both.
        fs::write(&global_cfg, "").expect("reset global cfg");
        fs::write(repo.path().join(".gitattributes"), "secret.txt -filter\n")
            .expect("write repo attrs");
        check("secret.txt").expect("a repository `-filter` overrides the system rule");

        // Production asks Git where the system file is: what the stage
        // reads is the location `git var GIT_ATTR_SYSTEM` reports.
        let reported = bare_test_git(repo.path())
            .env_remove("GIT_ATTR_NOSYSTEM")
            .env_remove("GIT_CONFIG_SYSTEM")
            .args(["var", "GIT_ATTR_SYSTEM"])
            .output()
            .expect("git var");
        if !reported.status.success() {
            // A Git before 2.42: the fallback must still name a location.
            assert!(system_attributes_beside_system_config(repo.path())
                .expect("fallback")
                .is_some());
            return;
        }
        let reported = PathBuf::from(String::from_utf8_lossy(&reported.stdout).trim());
        let production = resolve_outside_sources(
            repo.path(),
            sources(&global_cfg, &system_cfg, None),
            OutsidePurpose::Stage,
        )
        .expect("production sources");
        // The resolver honors the user's `GIT_ATTR_NOSYSTEM` as Git does: the
        // expectation follows the same environment instead of changing it.
        let disabled = system_attributes_disabled(std::env::var_os("GIT_ATTR_NOSYSTEM"))
            .expect("GIT_ATTR_NOSYSTEM of the test run");
        assert_eq!(
            production.system_attributes_location,
            (!disabled).then(|| reported.clone())
        );
        // A Git too old for `git var GIT_ATTR_SYSTEM` is asked where its
        // system config is; the attributes file is beside it.
        assert_eq!(
            system_attributes_beside_system_config(repo.path()).expect("fallback"),
            Some(reported)
        );
    }

    /// The filter disambiguation rewrites `filter=unspecified` into a sentinel
    /// of the same length, so Git reads the copy exactly as it reads the
    /// source: a long line it reads still refuses on its driver, a line it
    /// drops (2048 bytes or more) stays dropped, its `!filter` included, and a
    /// file it reads is not pushed past the 100 MiB it ignores. A file no rule
    /// names stages, and a source holding a sentinel name refuses.
    #[test]
    fn filter_disambiguation_never_loses_a_rule_git_reads() {
        let _env = crate::test_env::lock();
        let repo = init_repo();
        fs::write(repo.path().join("a.txt"), "abc\n").expect("write a");
        fs::write(repo.path().join("plain.txt"), "abc\n").expect("write plain");
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        fs::write(&global_cfg, "").expect("global");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        fs::write(
            &system_cfg,
            "[filter \"unspecified\"]\n\tclean = tr a-z A-Z\n",
        )
        .expect("system");
        let system_attrs = cfg_dir.path().join("gitattributes");
        let stage = |path: &str| {
            git_stage_with_sources(
                CodingGitStageRequest {
                    workspace_root: path_to_string(repo.path()),
                    paths: vec![path.to_string()],
                    dry_run: false,
                },
                sources(&global_cfg, &system_cfg, Some(&system_attrs)),
            )
        };
        let refuses = |what: &str| {
            let err = stage("a.txt").expect_err(what);
            assert!(err.contains("filter=unspecified"), "{what}: {err}");
            assert!(index_lacks(repo.path(), "a.txt"), "{what}");
        };

        // 2040 bytes: Git reads it and a plain `git add` would clean `a.txt`.
        let long = format!("a.txt {}filter=unspecified\n", "text ".repeat(403));
        assert!(long.trim_end().len() < 2048);
        fs::write(&system_attrs, &long).expect("long rule");
        refuses("the long rule is read and its driver refuses");
        stage("plain.txt").expect("a file the long rule does not name stages");
        assert!(!index_lacks(repo.path(), "plain.txt"));

        // Git drops the second line (2048 bytes or more): its `!filter` must
        // not hide the first line's driver.
        fs::write(
            &system_attrs,
            format!(
                "a.txt filter=unspecified\na.txt {}filter=unspecified !filter\n",
                "text ".repeat(410)
            ),
        )
        .expect("dropped line");
        refuses("a line Git drops stays dropped");

        // 216 lines of 2038 bytes (about 440 KB): the copy keeps its size, so
        // Git still reads the first rule.
        fs::write(
            &system_attrs,
            format!(
                "a.txt filter=unspecified\n{}",
                format!(
                    "{}b.txt {}filter=unspecified\n",
                    " ".repeat(1000),
                    "x ".repeat(507)
                )
                .repeat(216)
            ),
        )
        .expect("many long lines");
        refuses("a large source keeps its size");

        // The same rule on a short line refuses on its driver, as before.
        fs::write(&system_attrs, "a.txt filter=unspecified\n").expect("short rule");
        refuses("a configured driver refuses");

        // Patterns are read as Git reads them: an unclosed quote is a literal
        // character of the pattern (the states after it still apply), and a
        // valid quoted pattern, with a space or an octal escape, is unquoted.
        #[cfg(unix)]
        {
            fs::write(repo.path().join("\"a.txt"), "abc\n").expect("write quoted");
            fs::write(&system_attrs, "\"a.txt filter=unspecified\n").expect("unclosed quote");
            let err = stage("\"a.txt").expect_err("an unclosed quote is read literally");
            assert!(err.contains("filter=unspecified"), "{err}");
            assert!(index_lacks(repo.path(), "\"a.txt"));
        }
        fs::write(repo.path().join("a b.txt"), "abc\n").expect("write spaced");
        fs::write(&system_attrs, "\"a b.txt\" filter=unspecified\n").expect("quoted");
        let err = stage("a b.txt").expect_err("a quoted pattern with a space");
        assert!(err.contains("filter=unspecified"), "{err}");
        assert!(index_lacks(repo.path(), "a b.txt"));
        fs::write(&system_attrs, "\"\\141.txt\" filter=unspecified\n").expect("octal");
        refuses("an octal escape names a.txt");

        // Git reads a line only up to a NUL: the driver before it still
        // applies, on the first line or a later one.
        for source in [
            &b"a.txt filter=unspecified\0xxx\n"[..],
            &b"b.txt text\na.txt filter=unspecified\0 !filter\nc.txt -text\n"[..],
        ] {
            fs::write(&system_attrs, source).expect("nul rule");
            let err = stage("a.txt").expect_err("a NUL byte refuses");
            assert!(err.contains("NUL"), "{err}");
            assert!(index_lacks(repo.path(), "a.txt"));
        }

        // A source naming a sentinel cannot be disambiguated.
        for sentinel in [SENTINEL_UNSET_FILTER, SENTINEL_UNSPECIFIED_FILTER] {
            fs::write(
                &system_attrs,
                format!("a.txt filter=unspecified\nb.txt filter={sentinel}\n"),
            )
            .expect("sentinel rule");
            let err = stage("a.txt").expect_err("a sentinel name refuses");
            assert!(err.contains(sentinel), "{err}");
            assert!(index_lacks(repo.path(), "a.txt"));
        }
    }

    /// For every path, Git reads the rewritten copy exactly as the source,
    /// with only the ambiguous values renamed: the line parser follows Git's
    /// (blanks, quoted and unquoted patterns, unclosed quotes, unknown and
    /// octal escapes, a form feed inside a pattern or a value, macros).
    #[test]
    fn filter_token_rewrite_is_read_by_git_as_the_source() {
        let source: &[u8] = b"\"q.txt filter=unspecified\n\
            a\\ filter=unset\n\
            \"r\\q.txt\" filter=unspecified\n\
            f.txt\x0cfilter=unspecified\n\
            g.txt filter=unspecified\x0cz\n\
            \"s p.txt\"filter=unspecified\n\
            \x0ch.txt filter=unset\n\
            \"\\150.txt\" filter=unspecified\n\
            \"\\9.txt\" filter=unset\n\
            [attr]m filter=unspecified\n\
            m.txt m\n\
            \tt.txt\tfilter=unset\r\n\
            u.txt filter=unspecified -filter !filter filter=unset\n\
            \"w\\9 filter=unset k=\"\n\
            \"o\\1x filter=unspecified k=\"\n";
        let rewritten = rewrite_ambiguous_filter_tokens(source, AttrReader::File).expect("rewrite");
        assert_eq!(rewritten.len(), source.len());
        let paths: &[&[u8]] = &[
            b"\"q.txt",
            b"q.txt",
            b"a\\",
            b"a",
            b"\"rq.txt\"",
            b"rq.txt",
            b"f.txt",
            b"g.txt",
            b"s p.txt",
            b"h.txt",
            b"\x0ch.txt",
            b"\"9.txt\"",
            b"9.txt",
            b"m.txt",
            b"t.txt",
            b"u.txt",
            b"\"w9",
            b"\"o1x",
        ];
        let read = |attrs: &[u8]| {
            let dir = tempfile::tempdir().expect("dir");
            run(dir.path(), &["init", "-q"]);
            fs::write(dir.path().join(".gitattributes"), attrs).expect("attrs");
            let mut child = test_git_cmd(dir.path())
                .args(["check-attr", "-z", "--stdin", "filter"])
                // Only the file under test: no system or default global
                // attributes from the machine running the test.
                .env("GIT_ATTR_NOSYSTEM", "1")
                .env("XDG_CONFIG_HOME", dir.path())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("check-attr");
            let mut input = Vec::new();
            for path in paths {
                input.extend_from_slice(path);
                input.push(0);
            }
            std::io::Write::write_all(child.stdin.as_mut().expect("stdin"), &input).expect("write");
            let out = child.wait_with_output().expect("output");
            assert!(out.status.success());
            out.stdout
        };
        let original = read(source);
        let copy = read(&rewritten);
        let renamed = copy
            .split(|&b| b == 0)
            .map(|field| match field {
                f if f == SENTINEL_UNSET_FILTER.as_bytes() => b"unset".as_slice(),
                f if f == SENTINEL_UNSPECIFIED_FILTER.as_bytes() => b"unspecified".as_slice(),
                f => f,
            })
            .collect::<Vec<_>>()
            .join(&0u8);
        assert_eq!(
            String::from_utf8_lossy(&renamed),
            String::from_utf8_lossy(&original)
        );
        // Every literal token Git reads is renamed in the copy, so a value
        // left `unset` or `unspecified` there is a real state.
        let answers: Vec<(String, String)> = copy
            .split(|&b| b == 0)
            .collect::<Vec<_>>()
            .chunks(3)
            .filter(|chunk| chunk.len() == 3)
            .map(|chunk| {
                (
                    String::from_utf8_lossy(chunk[0]).into_owned(),
                    String::from_utf8_lossy(chunk[2]).into_owned(),
                )
            })
            .collect();
        let (u, s) = (SENTINEL_UNSET_FILTER, SENTINEL_UNSPECIFIED_FILTER);
        let expected: Vec<(&str, &str)> = vec![
            ("\"q.txt", s),
            ("q.txt", "unspecified"),
            ("a\\", "unspecified"),
            ("a", "unspecified"),
            ("\"rq.txt\"", s),
            ("rq.txt", "unspecified"),
            ("f.txt", "unspecified"),
            ("g.txt", "unspecified\x0cz"),
            ("s p.txt", s),
            ("h.txt", s),
            ("\x0ch.txt", u),
            ("\"9.txt\"", u),
            ("9.txt", "unspecified"),
            ("m.txt", s),
            ("t.txt", u),
            ("u.txt", u),
            ("\"w9", u),
            ("\"o1x", s),
        ];
        assert_eq!(
            answers,
            expected
                .iter()
                .map(|(p, v)| (p.to_string(), v.to_string()))
                .collect::<Vec<_>>()
        );
    }

    /// The rewrite keeps every byte but the ambiguous tokens, every line's
    /// length and the file's size, whatever the line end, a byte order mark,
    /// a line Git drops, a macro, or quoted and escaped patterns.
    #[test]
    fn filter_token_rewrite_keeps_every_line_and_the_file_size() {
        assert_eq!(SENTINEL_UNSET_FILTER.len(), "unset".len());
        assert_eq!(SENTINEL_UNSPECIFIED_FILTER.len(), "unspecified".len());
        let long = format!("a.txt {}filter=unspecified !filter\n", "text ".repeat(410));
        let source = [
            "\u{FEFF}x filter=unset\r\n".to_string(),
            "# filter=unset in a comment\n".to_string(),
            "[attr]m filter=unspecified -text\n".to_string(),
            "\"q\\\" p\" -filter !filter filter=lfs filter=unspecified\n".to_string(),
            "e\\ x filter=unset\n".to_string(),
            long.clone(),
            "last filter=unspecified".to_string(),
        ]
        .concat();
        let rewritten =
            rewrite_ambiguous_filter_tokens(source.as_bytes(), AttrReader::File).expect("rewrite");
        assert_eq!(rewritten.len(), source.len());
        let expected = source
            .replace(
                "x filter=unset\r",
                &format!("x filter={SENTINEL_UNSET_FILTER}\r"),
            )
            .replace(
                "e\\ x filter=unset",
                &format!("e\\ x filter={SENTINEL_UNSET_FILTER}"),
            )
            .replace(
                "filter=unspecified",
                &format!("filter={SENTINEL_UNSPECIFIED_FILTER}"),
            );
        assert_eq!(String::from_utf8(rewritten).expect("utf8"), expected);
        assert!(expected.contains("# filter=unset in a comment"));
        assert!(expected.contains("-filter !filter filter=lfs"));
        for sentinel in [SENTINEL_UNSET_FILTER, SENTINEL_UNSPECIFIED_FILTER] {
            assert!(rewrite_ambiguous_filter_tokens(
                format!("x y{sentinel}\n").as_bytes(),
                AttrReader::File
            )
            .expect_err("a sentinel in a source refuses")
            .contains(sentinel));
        }
    }

    /// Attribute lookups are batched by command-line length as well as by
    /// count, against the budget left once the call's fixed arguments (the
    /// isolation overrides, those mirrored from repository config included)
    /// are counted: the same number of short paths fits in one call, long ones
    /// are split so every full command line stays within the Windows limit.
    #[test]
    fn attr_candidate_batches_respect_the_command_line_budget() {
        let repo = init_repo();
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let fixed_args = ls_tree_attr_fixed_args(oid);
        let fixed_cmd = build_isolated_git_command(repo.path(), &fixed_args, &[]).expect("cmd");
        let fixed_chars: usize = std::iter::once(fixed_cmd.get_program())
            .chain(fixed_cmd.get_args())
            .map(|a| windows_quoted_len(a.as_encoded_bytes()))
            .sum();
        let budget = attr_candidate_char_budget(&fixed_cmd);
        assert_eq!(
            budget,
            WINDOWS_COMMAND_LINE_LIMIT - COMMAND_LINE_PROGRAM_ALLOWANCE - fixed_chars
        );

        let short: Vec<Vec<u8>> = (0..256)
            .map(|i| format!("d{i}/.gitattributes").into_bytes())
            .collect();
        let batches = attr_candidate_batches(&short, ATTR_CANDIDATES_PER_CALL, budget);
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 256);

        let long: Vec<Vec<u8>> = (0..256)
            .map(|i| format!("{}{i:03}/.gitattributes", "x".repeat(150)).into_bytes())
            .collect();
        let batches = attr_candidate_batches(&long, ATTR_CANDIDATES_PER_CALL, budget);
        assert!(batches.len() > 1, "{}", batches.len());
        assert_eq!(batches.iter().map(|b| b.len()).sum::<usize>(), 256);
        for batch in &batches {
            let paths: usize = batch.iter().map(|p| windows_quoted_len(p)).sum();
            assert!(
                COMMAND_LINE_PROGRAM_ALLOWANCE + fixed_chars + paths <= WINDOWS_COMMAND_LINE_LIMIT,
                "{paths}"
            );
        }

        // Overrides mirrored from repository config take command-line room:
        // with more of them the budget shrinks by their length.
        for i in 0..50 {
            run(
                repo.path(),
                &["config", &format!("filter.driver{i}.clean"), "cat"],
            );
        }
        let busier = attr_candidate_char_budget(
            &build_isolated_git_command(repo.path(), &fixed_args, &[]).expect("cmd"),
        );
        assert!(busier < budget, "{busier} < {budget}");

        // Quotes and backslashes count twice; a lone oversized path still gets
        // its own batch; the count cap still applies with room to spare.
        assert_eq!(windows_quoted_len(br#"a"b\c"#), 5 + 2 + 3);
        let oversized = vec![vec![b'x'; 100]];
        assert_eq!(attr_candidate_batches(&oversized, 256, 10).len(), 1);
        let count_capped: Vec<Vec<u8>> = (0..600).map(|i| format!("{i}").into_bytes()).collect();
        assert_eq!(
            attr_candidate_batches(&count_capped, ATTR_CANDIDATES_PER_CALL, usize::MAX).len(),
            3
        );
        assert!(attr_candidate_batches(&[], ATTR_CANDIDATES_PER_CALL, budget).is_empty());

        // The calls the committed-attributes lookup makes: every full command
        // line (program, isolation overrides, `ls-tree` arguments, paths)
        // fits, and together they list every candidate once.
        let calls = attr_lookup_calls(repo.path(), oid, &long).expect("calls");
        assert!(calls.len() > 1, "{}", calls.len());
        let mut listed = 0;
        for (chunk, args) in &calls {
            let cmd = build_isolated_git_command(repo.path(), args, &[]).expect("cmd");
            let chars: usize = std::iter::once(cmd.get_program())
                .chain(cmd.get_args())
                .map(|a| windows_quoted_len(a.as_encoded_bytes()))
                .sum();
            assert!(
                chars + COMMAND_LINE_PROGRAM_ALLOWANCE <= WINDOWS_COMMAND_LINE_LIMIT,
                "{chars}"
            );
            listed += chunk.len();
        }
        assert_eq!(listed, long.len());
    }

    /// Sources for a stage test: an empty global config, the given system
    /// config, and the given system attributes file (a missing path: none).
    fn stage_with(
        repo: &Path,
        path: &str,
        global_cfg: &Path,
        system_cfg: &Path,
        system_attrs: &Path,
    ) -> Result<CodingGitStageResult, String> {
        git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: path_to_string(repo),
                paths: vec![path.to_string()],
                dry_run: false,
            },
            sources(global_cfg, system_cfg, Some(system_attrs)),
        )
    }

    fn index_blob(repo: &Path, path: &str) -> Vec<u8> {
        let out = test_git_cmd(repo)
            .args(["cat-file", "-p", &format!(":{path}")])
            .output()
            .expect("cat-file");
        assert!(out.status.success(), "{path} is not in the index");
        out.stdout
    }

    /// The stage writes the bytes a plain `git add` writes: the line-ending
    /// config of the system scope and the `text` attribute of the system
    /// attributes file apply, so CRLF content is stored with LF as in a
    /// terminal, where the isolated add alone would store CRLF.
    #[test]
    fn git_stage_writes_the_line_endings_a_plain_git_add_writes() {
        let _env = crate::test_env::lock();
        let repo = init_repo();
        let twin = init_repo();
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        fs::write(&global_cfg, "").expect("write global cfg");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        fs::write(&system_cfg, "[core]\n\tautocrlf = true\n").expect("write system cfg");
        let no_system_attrs = cfg_dir.path().join("absent-gitattributes");
        for dir in [repo.path(), twin.path()] {
            fs::write(dir.join("crlf.txt"), "a\r\nb\r\n").expect("write crlf");
        }

        stage_with(
            repo.path(),
            "crlf.txt",
            &global_cfg,
            &system_cfg,
            &no_system_attrs,
        )
        .expect("stage");
        // The plain add reads the same config and no attributes from this
        // machine (no system file, no default global one).
        let plain = bare_test_git(twin.path())
            .env("GIT_CONFIG_GLOBAL", &global_cfg)
            .env("GIT_CONFIG_SYSTEM", &system_cfg)
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("HOME", cfg_dir.path())
            .env("XDG_CONFIG_HOME", cfg_dir.path())
            .env_remove("GIT_CONFIG_NOSYSTEM")
            .args(["add", "crlf.txt"])
            .output()
            .expect("plain git add");
        assert!(plain.status.success());
        assert_eq!(index_blob(repo.path(), "crlf.txt"), b"a\nb\n");
        assert_eq!(
            index_blob(repo.path(), "crlf.txt"),
            index_blob(twin.path(), "crlf.txt"),
            "the stage and a plain git add store the same bytes"
        );
        // Status reads the working tree the same way: the CRLF file is
        // staged and unchanged, as `git status` shows it, not modified.
        let status = git_status_with_sources(
            path_to_string(repo.path()),
            None,
            sources(&global_cfg, &system_cfg, Some(&no_system_attrs)),
        )
        .expect("status");
        assert!(
            status.staged.iter().any(|f| f.path == "crlf.txt"),
            "{status:?}"
        );
        assert!(
            !status.unstaged.iter().any(|f| f.path == "crlf.txt"),
            "{status:?}"
        );
        let diff = git_diff_with_sources(
            CodingGitDiffRequest {
                workspace_root: path_to_string(repo.path()),
                paths: None,
                staged: false,
                max_bytes: None,
            },
            sources(&global_cfg, &system_cfg, Some(&no_system_attrs)),
        )
        .expect("diff");
        assert_eq!(diff.file_count, 0, "{diff:?}");

        // A bare `autocrlf` is true for Git, so it normalizes too.
        fs::write(&system_cfg, "[core]\n\tautocrlf\n").expect("bare autocrlf");
        fs::write(repo.path().join("bare.txt"), "p\r\nq\r\n").expect("write bare");
        stage_with(
            repo.path(),
            "bare.txt",
            &global_cfg,
            &system_cfg,
            &no_system_attrs,
        )
        .expect("stage with a bare autocrlf");
        assert_eq!(index_blob(repo.path(), "bare.txt"), b"p\nq\n");

        // A `text` rule in the system attributes file normalizes too.
        fs::write(&system_cfg, "").expect("reset system cfg");
        let system_attrs = cfg_dir.path().join("gitattributes");
        fs::write(&system_attrs, "*.dat text\n").expect("write system attrs");
        fs::write(repo.path().join("data.dat"), "x\r\ny\r\n").expect("write dat");
        stage_with(
            repo.path(),
            "data.dat",
            &global_cfg,
            &system_cfg,
            &system_attrs,
        )
        .expect("stage dat");
        assert_eq!(index_blob(repo.path(), "data.dat"), b"x\ny\n");
    }

    /// An invalid conversion value refuses the stage without echoing it, and
    /// an `attr.tree` the check cannot follow refuses as well.
    #[test]
    fn git_stage_refuses_invalid_conversion_config_and_attr_tree() {
        let _env = crate::test_env::lock();
        let repo = init_repo();
        fs::write(repo.path().join("plain.txt"), "abc\n").expect("write plain");
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        fs::write(&system_cfg, "").expect("write system cfg");
        let no_system_attrs = cfg_dir.path().join("absent-gitattributes");
        let secret = "s3cr3t-autocrlf-token";
        for (key, value) in [("autocrlf", secret), ("safecrlf", secret)] {
            fs::write(&global_cfg, format!("[core]\n\t{key} = {value}\n")).expect("write global");
            let err = stage_with(
                repo.path(),
                "plain.txt",
                &global_cfg,
                &system_cfg,
                &no_system_attrs,
            )
            .expect_err("an invalid conversion value must refuse");
            assert!(err.contains(&format!("core.{key}")), "{err}");
            assert!(!err.contains(secret), "{err}");
        }
        for value in ["input", "TRUE", "off", "1", "warn"] {
            let key = if value == "warn" {
                "safecrlf"
            } else {
                "autocrlf"
            };
            fs::write(&global_cfg, format!("[core]\n\t{key} = {value}\n")).expect("write global");
            stage_with(
                repo.path(),
                "plain.txt",
                &global_cfg,
                &system_cfg,
                &no_system_attrs,
            )
            .unwrap_or_else(|e| panic!("core.{key}={value} is valid for Git: {e}"));
        }

        fs::write(&global_cfg, "[attr]\n\ttree = HEAD\n").expect("write global");
        let err = stage_with(
            repo.path(),
            "plain.txt",
            &global_cfg,
            &system_cfg,
            &no_system_attrs,
        )
        .expect_err("attr.tree must refuse");
        assert!(err.contains("attr.tree"), "{err}");
    }

    #[test]
    fn git_stderr_is_sanitized_of_config_values() {
        let repo = init_repo();
        let secret = "s3cr3t-config-token";
        run(repo.path(), &["config", "core.ignorecase", secret]);
        let out = test_git_cmd(repo.path())
            .env("LC_ALL", "C")
            .args(["ls-files"])
            .output()
            .expect("ls-files");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(secret), "Git echoes the value: {stderr}");
        let clean = sanitize_git_stderr(&stderr);
        assert!(!clean.contains(secret), "{clean}");
        assert!(clean.contains("core.ignorecase"), "{clean}");
        run(repo.path(), &["config", "--unset", "core.ignorecase"]);
        assert_eq!(
            sanitize_git_stderr(
                "error: malformed value for push.default: s3cr3t\nerror: must be one of nothing"
            ),
            "error: malformed value for push.default: <redacted>\nerror: must be one of nothing"
        );
        assert_eq!(
            sanitize_git_stderr(&format!(
                "fatal: unable to access '{}'",
                credential_url("s3cr3t", "example.test/r.git/")
            )),
            "fatal: unable to access 'https://***@example.test/r.git/'"
        );
    }

    #[test]
    fn effective_config_lists_every_value_of_a_list_key() {
        let repo = init_repo();
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        fs::write(&global_cfg, "[branch \"main\"]\n\tmerge = refs/heads/g\n").expect("global");
        run(
            repo.path(),
            &["config", "--add", "branch.main.merge", "refs/heads/a"],
        );
        run(repo.path(), &["config", "--add", "branch.main.merge", ""]);
        assert_eq!(
            read_effective_git_config_all(
                repo.path(),
                "branch.main.merge",
                Some(&global_cfg),
                None
            )
            .expect("read"),
            vec![
                b"refs/heads/g".to_vec(),
                b"refs/heads/a".to_vec(),
                Vec::new()
            ]
        );
        assert!(read_effective_git_config_all(
            repo.path(),
            "branch.none.merge",
            Some(&global_cfg),
            None
        )
        .expect("read")
        .is_empty());
    }

    /// Git skips a UTF-8 byte order mark at the start of each attributes
    /// file: in the snapshot the global file follows the system one, and its
    /// first rule must still apply.
    #[test]
    fn outside_attributes_keep_each_file_s_byte_order_mark_skipped() {
        let _env = crate::test_env::lock();
        let repo = init_repo();
        fs::write(repo.path().join("big.bin"), "data").expect("write");
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        fs::write(&system_cfg, "").expect("system cfg");
        let system_attrs = cfg_dir.path().join("gitattributes");
        fs::write(&system_attrs, "*.c diff=cpp\n").expect("system attrs");
        let global_attrs = cfg_dir.path().join("attributes");
        fs::write(&global_attrs, b"\xEF\xBB\xBF*.bin filter=lfs\n").expect("bom attrs");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        fs::write(
            &global_cfg,
            format!(
                "[core]\n\tattributesFile = {}\n",
                global_attrs.to_string_lossy().replace('\\', "/")
            ),
        )
        .expect("global cfg");
        let err = reject_disabled_filters_for_stage_with_sources(
            repo.path(),
            &["big.bin".into()],
            Some(&global_cfg),
            Some(&system_cfg),
            Some(&system_attrs),
        )
        .expect_err("the rule after the BOM applies");
        assert!(err.contains("filter=lfs"), "{err}");
    }

    /// Git drops one byte order mark at the start of each attributes file; a
    /// second one is part of the first pattern. The snapshot opens with a
    /// mark of its own, so Git reads a doubled mark in the source that comes
    /// first as it reads it in that file (the system file, or the global one
    /// after an empty system file), and a single mark is still skipped.
    #[test]
    fn outside_attributes_keep_a_second_byte_order_mark_in_the_first_pattern() {
        let _env = crate::test_env::lock();
        let repo = init_repo();
        let bom = "\u{feff}";
        let bom_name = format!("{bom}a.txt");
        fs::write(repo.path().join(&bom_name), "abc\n").expect("write mark name");
        fs::write(repo.path().join("a.txt"), "abc\r\n").expect("write crlf");
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        fs::write(
            &system_cfg,
            "[filter \"unspecified\"]\n\tclean = tr a-z A-Z\n",
        )
        .expect("system cfg");
        let system_attrs = cfg_dir.path().join("gitattributes");
        let global_attrs = cfg_dir.path().join("attributes");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        fs::write(
            &global_cfg,
            format!(
                "[core]\n\tattributesFile = {}\n",
                global_attrs.to_string_lossy().replace('\\', "/")
            ),
        )
        .expect("global cfg");
        let set = |system: &str, global: &str| {
            fs::write(&system_attrs, system).expect("system attrs");
            fs::write(&global_attrs, global).expect("global attrs");
        };
        let stage = |path: &str| {
            git_stage_with_sources(
                CodingGitStageRequest {
                    workspace_root: path_to_string(repo.path()),
                    paths: vec![path.to_string()],
                    dry_run: false,
                },
                sources(&global_cfg, &system_cfg, Some(&system_attrs)),
            )
        };
        let staged_crlf = |what: &str| {
            run(
                repo.path(),
                &["rm", "--cached", "-q", "--ignore-unmatch", "a.txt"],
            );
            stage("a.txt").expect(what);
            index_blob(repo.path(), "a.txt")
        };

        // Git reads `<mark>a.txt filter=unspecified`, which names the file
        // whose name starts with the mark: its driver refuses.
        set(&format!("{bom}{bom}a.txt filter=unspecified\n"), "");
        let err = stage(&bom_name).expect_err("the rule names the marked file");
        assert!(err.contains("filter=unspecified"), "{err}");
        assert!(index_lacks(repo.path(), &bom_name));

        // `<mark>*` does not name `a.txt`, so its CRLF reaches the index as is.
        let doubled = format!("{bom}{bom}* text eol=lf\n");
        set(&doubled, "");
        assert_eq!(staged_crlf("doubled mark, system file"), b"abc\r\n");
        set("", &doubled);
        assert_eq!(staged_crlf("doubled mark, global file"), b"abc\r\n");
        // With one mark Git skips it and `*` applies.
        set(&format!("{bom}* text eol=lf\n"), "");
        assert_eq!(staged_crlf("one mark"), b"abc\n");
    }

    /// A global or system `core.excludesFile` is read as a plain Git command
    /// reads it: status does not list what it ignores, and the stage refuses
    /// an ignored path as `git add` does. A bare or empty value follows Git.
    #[test]
    fn outside_excludes_file_is_honored_by_status_and_stage() {
        let _env = crate::test_env::lock();
        let repo = init_repo();
        fs::write(repo.path().join(".env"), "TOKEN=x\n").expect("write env");
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let ignore = cfg_dir.path().join("gitignore_global");
        fs::write(&ignore, ".env\n").expect("write ignore");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        fs::write(
            &global_cfg,
            format!(
                "[core]\n\texcludesFile = {}\n",
                ignore.to_string_lossy().replace('\\', "/")
            ),
        )
        .expect("global cfg");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        fs::write(&system_cfg, "").expect("system cfg");
        let overrides = sources(&global_cfg, &system_cfg, Some(absent_system_attributes()));

        let status =
            git_status_with_sources(path_to_string(repo.path()), None, overrides).expect("status");
        assert!(
            !status.untracked.iter().any(|f| f.path == ".env"),
            "{status:?}"
        );
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: path_to_string(repo.path()),
                paths: vec![".env".to_string()],
                dry_run: false,
            },
            overrides,
        )
        .expect_err("git add refuses an ignored path");
        assert!(err.contains("ignored"), "{err}");
        assert!(index_lacks(repo.path(), ".env"));

        // An empty value turns the excludes file off, as in Git.
        fs::write(&global_cfg, "[core]\n\texcludesFile =\n").expect("empty");
        let status =
            git_status_with_sources(path_to_string(repo.path()), None, overrides).expect("status");
        assert!(
            status.untracked.iter().any(|f| f.path == ".env"),
            "{status:?}"
        );
        // An `:(optional)` file that does not exist is unset for a Git that
        // knows the prefix (2.52 and later): the default excludes file stays
        // in force, nothing is turned off. An older Git reads the value as a
        // literal path, and so does the child: the expectation follows the
        // installed Git, asked directly.
        let optional_known = !bare_test_git(repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
            .args([
                "config",
                "--file",
                NULL_DEVICE,
                "--type",
                "path",
                "--default",
            ])
            .arg(":(optional)/nonexistent/aeroftp-ignore")
            .args(["--null", "--get", "aeroftp.path-probe"])
            .output()
            .expect("probe")
            .status
            .success();
        let passed = |read: &OutsideSources| {
            read.command_config()
                .into_iter()
                .find(|(key, _)| *key == "core.excludesFile")
                .map(|(_, value)| value)
        };
        let expected_optional =
            (!optional_known).then(|| OsString::from(":(optional)/nonexistent/aeroftp-ignore"));
        fs::write(
            &global_cfg,
            "[core]\n\texcludesFile = :(optional)/nonexistent/aeroftp-ignore\n",
        )
        .expect("optional");
        let read = resolve_outside_sources(repo.path(), overrides, OutsidePurpose::Read)
            .expect("optional sources");
        assert_eq!(
            passed(&read),
            expected_optional,
            "a missing optional excludes file must not turn the default off"
        );
        // The same when an earlier scope sets a file: the last value decides
        // and leaves the key unset, where `git config --type=path --get`
        // would answer the global file.
        fs::write(
            &global_cfg,
            format!(
                "[core]\n\texcludesFile = {}\n",
                ignore.to_string_lossy().replace('\\', "/")
            ),
        )
        .expect("global again");
        run(
            repo.path(),
            &[
                "config",
                "core.excludesFile",
                ":(optional)/nonexistent/aeroftp-ignore",
            ],
        );
        let typed_get = read_effective_git_config_entry(
            repo.path(),
            "core.excludesFile",
            Some("path"),
            Some(&global_cfg),
            Some(&system_cfg),
        )
        .expect("typed get");
        assert!(
            typed_get.is_some(),
            "the typed --get falls back to the global file"
        );
        let read = resolve_outside_sources(repo.path(), overrides, OutsidePurpose::Read)
            .expect("layered optional sources");
        assert_eq!(
            passed(&read),
            expected_optional,
            "the last optional value leaves the key unset"
        );
        run(
            repo.path(),
            &[
                "config",
                "core.attributesFile",
                ":(optional)/nonexistent/aeroftp-attributes",
            ],
        );
        fs::write(cfg_dir.path().join("attributes"), "*.bin filter=lfs\n").expect("attrs");
        fs::write(
            &global_cfg,
            format!(
                "[core]\n\tattributesFile = {}\n",
                cfg_dir
                    .path()
                    .join("attributes")
                    .to_string_lossy()
                    .replace('\\', "/")
            ),
        )
        .expect("global attributes");
        let attrs_list = read_effective_config_list(repo.path(), overrides).expect("list");
        assert_eq!(
            resolve_effective_attributes_file(repo.path(), &attrs_list, overrides)
                .expect("attributes"),
            None,
            "the last optional attributesFile leaves the global file unread"
        );
        run(repo.path(), &["config", "--unset", "core.excludesFile"]);
        run(repo.path(), &["config", "--unset", "core.attributesFile"]);
        // A bare key makes Git die; the operation refuses without running.
        fs::write(&global_cfg, "[core]\n\texcludesFile\n").expect("bare");
        let err = git_status_with_sources(path_to_string(repo.path()), None, overrides)
            .expect_err("a bare excludesFile refuses");
        assert!(err.contains("core.excludesFile"), "{err}");
    }

    fn index_lacks(repo: &Path, path: &str) -> bool {
        !test_git_cmd(repo)
            .args(["ls-files", "--error-unmatch", path])
            .output()
            .expect("ls-files")
            .status
            .success()
    }

    /// A read passes a global `attr.tree` on to the child; a bare `core.eol`
    /// is unset for Git, so it passes as an empty value; a bare
    /// `core.checkRoundtripEncoding` refuses, as Git dies on it.
    #[test]
    fn outside_config_for_reads_passes_attr_tree_and_bare_keys_as_git_reads_them() {
        let _env = crate::test_env::lock();
        let repo = init_repo();
        let cfg_dir = tempfile::tempdir().expect("cfg dir");
        let global_cfg = cfg_dir.path().join("global.gitconfig");
        let system_cfg = cfg_dir.path().join("system.gitconfig");
        fs::write(&system_cfg, "").expect("system cfg");
        let overrides = sources(&global_cfg, &system_cfg, Some(absent_system_attributes()));
        fs::write(&global_cfg, "[attr]\n\ttree = HEAD\n").expect("attr.tree");
        let read = resolve_outside_sources(repo.path(), overrides, OutsidePurpose::Read)
            .expect("read sources");
        assert!(read
            .command_config()
            .iter()
            .any(|(key, value)| *key == "attr.tree" && value == "HEAD"));
        git_status_with_sources(path_to_string(repo.path()), None, overrides)
            .expect("status with attr.tree");
        fs::write(&global_cfg, "[core]\n\teol\n").expect("bare eol");
        let read = resolve_outside_sources(repo.path(), overrides, OutsidePurpose::Read)
            .expect("a bare core.eol is unset");
        assert!(read
            .command_config()
            .iter()
            .any(|(key, value)| *key == "core.eol" && value.is_empty()));
        git_status_with_sources(path_to_string(repo.path()), None, overrides)
            .expect("status with a bare core.eol");
        fs::write(&global_cfg, "[core]\n\tcheckRoundtripEncoding\n").expect("bare list");
        let err = resolve_outside_sources(repo.path(), overrides, OutsidePurpose::Read)
            .err()
            .expect("a bare core.checkRoundtripEncoding refuses");
        assert!(err.contains("core.checkRoundtripEncoding"), "{err}");
    }

    #[test]
    fn git_bool_text_follows_git_parse_maybe_bool() {
        for valid in [
            "",
            "true",
            "Yes",
            "OFF",
            "0",
            "1",
            "-1",
            "+2",
            " 1",
            "1k",
            "2M",
            "1g",
            "0x10",
            "010",
            "0",
            "0k",
            "0G",
            "2147483647",
            "-2147483648",
            "2097151k",
        ] {
            assert!(is_git_bool_text(valid), "{valid:?}");
        }
        for invalid in [
            "maybe",
            "1x",
            "08",
            "0x",
            "3000000000",
            "4g",
            "1 ",
            "--1",
            // A number that fits Git's parser only until the unit multiplies
            // it: refused without overflowing.
            "332306998946228968225951765070086144k",
            "-332306998946228968225951765070086144g",
            "0x7fffffffffffffffffffffffffffffffk",
            "2147483648",
            "2097152k",
        ] {
            assert!(!is_git_bool_text(invalid), "{invalid:?}");
        }
    }

    /// Every config value an isolated child read is redacted from its error,
    /// whatever the message shape, a value holding a quote or a newline
    /// included; a URL without credentials stays readable.
    #[test]
    fn failed_git_errors_redact_every_config_value_the_child_read() {
        let repo = init_repo();
        let secret = "s3cr3t'quote\nand-newline-token";
        fs::write(
            repo.path().join(".git").join("config"),
            format!(
                "{}[core]\n\tignorecase = \"{}\"\n",
                fs::read_to_string(repo.path().join(".git").join("config")).expect("config"),
                secret.replace('\n', "\\n")
            ),
        )
        .expect("write config");
        let err = git_status(path_to_string(repo.path()), None).expect_err("bad boolean");
        for part in ["s3cr3t", "quote", "and-newline-token"] {
            assert!(!err.contains(part), "{part} leaked: {err}");
        }
        assert!(err.contains("core.ignorecase"), "{err}");

        // A value echoed in a message no shape rule knows (`Not a valid
        // object name <arg>`) is redacted all the same, on every runner.
        let repo = init_repo();
        let token = "s3cr3t-uncovered-token";
        run(repo.path(), &["config", "aero.note", token]);
        let args = str_git_args(["cat-file", "-t", token]);
        let plain = run_isolated_git_output(repo.path(), &args).expect("run");
        let with_config =
            run_isolated_git_output_with_extra_config(repo.path(), &args, &[]).expect("run");
        let with_stdin = run_isolated_git_output_with_stdin(repo.path(), &args, b"").expect("run");
        for out in [plain, with_config, with_stdin] {
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(!out.status.success());
            assert!(
                stderr.contains("<redacted>") && !stderr.contains(token),
                "{stderr}"
            );
        }

        let list = b"remote.origin.url\nhttps://github.com/acme/widget.git\0http.extraheader\nAUTHORIZATION: basic dG9rZW4=\0core.bare\nfalse\0core.x\0";
        let stderr = b"fatal: unable to access 'https://github.com/acme/widget.git/': AUTHORIZATION: basic dG9rZW4= rejected; false";
        assert_eq!(
            String::from_utf8(redact_config_values(stderr, list)).expect("utf8"),
            "fatal: unable to access 'https://github.com/acme/widget.git/': <redacted> rejected; false"
        );
        assert!(is_credential_free_url(b"git@github.com:acme/widget.git"));
        assert!(!is_credential_free_url(
            credential_url("pass", "example.test/r.git").as_bytes()
        ));
        assert!(!is_credential_free_url(
            b"https://example.test/r.git?token=abc"
        ));
        // Scheme-less `user:password@host[:port]` (an `http.proxy` form).
        assert!(!is_credential_free_url(b"alice:Pa55w0rd@proxy.corp:8080"));
        assert!(!is_credential_free_url(b"alice:Pa55w0rd@proxy.corp"));
        // A `name:token` value outside a URL key is never taken for an
        // scp-like URL; the same URL under `remote.<name>.url` is kept.
        let list = b"http.extraheader\nPRIVATE-TOKEN:glpat-abcdefgh\0remote.origin.url\ngit@github.com:acme/widget.git\0";
        let stderr =
            b"error: PRIVATE-TOKEN:glpat-abcdefgh rejected by git@github.com:acme/widget.git";
        assert_eq!(
            String::from_utf8(redact_config_values(stderr, list)).expect("utf8"),
            "error: <redacted> rejected by git@github.com:acme/widget.git"
        );
    }

    /// Git skips an attributes file of `ATTR_MAX_FILE_SIZE` bytes or more,
    /// so such a source refuses, and so does a snapshot of that size; one
    /// byte less is read. A sparse file keeps the source check cheap: the
    /// size refuses before anything is read.
    #[test]
    fn attributes_sources_refuse_at_git_s_size_limit() {
        let dir = tempfile::tempdir().expect("dir");
        let at_limit = dir.path().join("at-limit");
        fs::File::create(&at_limit)
            .and_then(|file| file.set_len(GIT_ATTR_MAX_FILE_SIZE))
            .expect("sparse file");
        let err = read_attributes_source(&at_limit).expect_err("the limit itself refuses");
        assert!(!err.is_empty());
        // The snapshot adds a byte order mark only to sources that still
        // begin with one, so a source one byte under the limit is read (as
        // Git reads it) and joined sources at the limit refuse.
        let under = GIT_ATTR_MAX_FILE_SIZE as usize - 1;
        let snapshot = attributes_snapshot_bytes(vec![Vec::new(), vec![b'#'; under]])
            .expect("one byte under the limit");
        assert_eq!(snapshot.len(), under);
        assert!(attributes_snapshot_bytes(vec![b"#\n".to_vec(), vec![b'#'; under - 1]]).is_err());
        assert_eq!(
            attributes_snapshot_bytes(vec![b"a x".to_vec(), b"b y\n".to_vec()]).expect("join"),
            b"a x\r\nb y\n"
        );
        assert_eq!(
            attributes_snapshot_bytes(vec![Vec::new(), b"\xEF\xBB\xBFb y\n".to_vec()])
                .expect("mark"),
            b"\xEF\xBB\xBF\xEF\xBB\xBFb y\n"
        );
        let small = dir.path().join("small");
        fs::write(&small, "*.bin -text\n").expect("small");
        assert_eq!(
            read_attributes_source(&small).expect("small reads"),
            Some(b"*.bin -text\n".to_vec())
        );
    }

    /// `GIT_ATTR_NOSYSTEM` is read as Git's boolean: true turns the system
    /// file off, false or absent keeps it, anything else refuses (Git dies).
    #[test]
    fn git_attr_nosystem_is_read_as_git_reads_it() {
        assert!(!system_attributes_disabled(None).expect("absent"));
        for (value, disabled) in [("1", true), ("yes", true), ("0", false), ("", false)] {
            assert_eq!(
                system_attributes_disabled(Some(OsString::from(value))).expect(value),
                disabled,
                "{value:?}"
            );
        }
        let err =
            system_attributes_disabled(Some(OsString::from("maybe"))).expect_err("not a boolean");
        assert!(err.contains("GIT_ATTR_NOSYSTEM"), "{err}");
    }

    /// The message-shape net covers the diagnostics that echo a value.
    #[test]
    fn git_stderr_shapes_that_echo_a_value_are_redacted() {
        for (stderr, kept) in [
            ("fatal: bad boolean config value 'a'b' for 'core.bare'", "for 'core.bare'"),
            ("fatal: bad numeric config value 'x\ny' for 'pack.depth' in file .git/config: invalid unit", "for 'pack.depth'"),
            ("error: invalid color value: s3cr3t", "invalid color value"),
            ("fatal: Invalid untracked files mode 's3cr3t'", "files mode"),
            ("fatal: Invalid cleanup mode s3cr3t", "cleanup mode"),
            ("fatal: invalid mode for object creation: s3cr3t", "object creation"),
            ("error: bogus config parameter: s3cr3t", "config parameter"),
            ("error: malformed value for push.default: s3\ncr3t\nerror: must be one of nothing", "error: must be one of nothing"),
            ("fatal: Unknown value for 'diff.submodule' config variable: 's3cr3t'", "config variable"),
        ] {
            let clean = sanitize_git_stderr(stderr);
            assert!(!clean.contains("s3") && !clean.contains("cr3t") && !clean.contains("'b'"), "{clean}");
            assert!(clean.contains(kept), "{kept} lost: {clean}");
        }
    }

    /// The committed-attributes lookup itself stays within the Windows
    /// command-line limit: every `ls-tree` it runs, counted in full.
    #[test]
    fn committed_attribute_lookup_commands_fit_the_windows_command_line() {
        let repo = init_repo();
        let head = rev_parse_head(repo.path());
        let paths: BTreeSet<Vec<u8>> = (0..300)
            .map(|i| format!("{}{i:03}/file.txt", "d".repeat(150)).into_bytes())
            .collect();
        let (entries, commands) =
            recording_git_commands(|| committed_attribute_entries(repo.path(), &head, &paths));
        entries.expect("lookup");
        let ls_trees: Vec<_> = commands
            .iter()
            .filter(|cmd| cmd.iter().any(|arg| arg == "ls-tree"))
            .collect();
        assert!(ls_trees.len() > 1, "{} ls-tree calls", ls_trees.len());
        for cmd in ls_trees {
            let chars: usize = cmd
                .iter()
                .map(|a| windows_quoted_len(a.as_encoded_bytes()))
                .sum();
            assert!(
                chars + COMMAND_LINE_PROGRAM_ALLOWANCE <= WINDOWS_COMMAND_LINE_LIMIT,
                "{chars}"
            );
        }
    }

    fn rev_parse_head(repo: &Path) -> String {
        let out = test_git_cmd(repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn literal_unix_backslash_parent_like_filename_round_trips_status_to_stage() {
        let dir = init_repo();
        let weird_name = r"draft\..\notes.txt";
        fs::write(dir.path().join(weird_name), "hello\n").expect("write weird file");

        let status = git_status(path_to_string(dir.path()), None).expect("git_status");
        assert!(
            status.untracked.iter().any(|p| p.path == weird_name),
            "status must decode literal backslash name: {:?}",
            status.untracked
        );

        let staged = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec![weird_name.to_string()],
            dry_run: false,
        })
        .expect("literal Unix backslash filename must round-trip from status to stage");
        assert!(staged.staged);

        let index_out = test_git_cmd(dir.path())
            .args(["diff", "--cached", "--name-only", "-z"])
            .output()
            .expect("diff cached");
        let names: Vec<&[u8]> = index_out
            .stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(names, vec![weird_name.as_bytes()]);

        // The same kind of name spelled as an absolute path keeps its meaning.
        let abs_name = r"other\..\abs.txt";
        fs::write(dir.path().join(abs_name), "abs\n").expect("write absolute-form file");
        let absolute = path_to_string(&dir.path().join(abs_name));
        git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec![absolute],
            dry_run: false,
        })
        .expect("absolute literal backslash filename must stage too");
        let index_out = test_git_cmd(dir.path())
            .args(["diff", "--cached", "--name-only", "-z"])
            .output()
            .expect("diff cached");
        let mut names: Vec<&[u8]> = index_out
            .stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .collect();
        names.sort();
        assert_eq!(names, vec![weird_name.as_bytes(), abs_name.as_bytes()]);

        // Real parent traversal must still be rejected, in both spellings.
        let traversal_err = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec!["../notes.txt".to_string()],
            dry_run: true,
        })
        .expect_err("real parent traversal must be rejected");
        assert!(traversal_err.contains(".."), "{traversal_err}");
        let absolute_traversal = format!("{}/../notes.txt", path_to_string(dir.path()));
        let traversal_err = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(dir.path()),
            paths: vec![absolute_traversal],
            dry_run: true,
        })
        .expect_err("real absolute parent traversal must be rejected");
        assert!(traversal_err.contains(".."), "{traversal_err}");
    }

    #[test]
    fn lfs_blob_batch_rejects_missing_mismatched_and_truncated_objects() {
        for mut data in [
            b"abc missing\n".as_slice(),
            b"def blob 1\nx\n",
            b"abc blob 2\nx\n",
            b"abc blob 1\nx",
        ] {
            assert!(take_batch_blob(&mut data, "abc").is_err());
        }
        let mut batch = b"abc blob 2\nx\0\ndef blob 0\n\n".as_slice();
        assert_eq!(take_batch_blob(&mut batch, "abc").unwrap(), b"x\0");
        assert!(take_batch_blob(&mut batch, "def").unwrap().is_empty());
        assert!(batch.is_empty());
    }

    #[test]
    fn filter_output_must_match_every_requested_path() {
        let paths = [b"a", b"b"];
        let valid = b"a\0filter\0unset\0b\0filter\0unspecified\0";
        assert_eq!(checked_filter_values(valid, paths).unwrap().len(), 2);
        assert!(checked_filter_values(&valid[..valid.len() - 1], paths).is_err());
        assert!(checked_filter_values(valid, [b"b", b"a"]).is_err());
        assert!(checked_filter_values(valid, [b"a"]).is_err());
        assert!(checked_filter_values(valid, [b"a", b"b", b"c"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn git_stage_follows_a_symlinked_global_attributes_file_like_git() {
        let repo = init_repo();
        let config = repo.path().join("global.config");
        fs::write(
            &config,
            "[core]\n attributesFile = linked.attrs\n[filter \"unset\"]\n clean = cat\n",
        )
        .unwrap();
        fs::write(repo.path().join("attrs"), "*.dat filter=unset\n").unwrap();
        std::os::unix::fs::symlink("attrs", repo.path().join("linked.attrs")).unwrap();
        fs::write(repo.path().join("item.dat"), "data").unwrap();
        let err = reject_disabled_filters_for_stage_with_global_config(
            repo.path(),
            &["item.dat".into()],
            Some(&config),
        )
        .unwrap_err();
        // Git follows the link, so its rule applies: the configured
        // `filter=unset` driver would run, and the stage refuses the path.
        assert!(err.contains("item.dat"), "{err}");
    }

    #[test]
    fn git_stage_distinguishes_unset_filter_driver_from_explicit_minus_filter() {
        let repo = init_repo();
        run(repo.path(), &["config", "filter.unset.clean", "tr a-z A-Z"]);
        fs::write(
            repo.path().join(".gitattributes"),
            "*.drv filter=unset\n*.exempt -filter\n*.override filter=unset\nkeep.override -filter\n",
        )
        .expect("write attrs");
        fs::write(repo.path().join("a.drv"), "hi\n").expect("write a.drv");
        fs::write(repo.path().join("b.exempt"), "hi\n").expect("write b.exempt");
        fs::write(repo.path().join("keep.override"), "hi\n").expect("write keep.override");

        let err = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(repo.path()),
            paths: vec!["a.drv".to_string()],
            dry_run: false,
        })
        .expect_err("filter=unset with configured driver named unset must be refused");
        assert!(err.contains("filter=unset"), "{err}");

        let staged_after_refusal = test_git_cmd(repo.path())
            .args(["diff", "--cached", "--name-only"])
            .output()
            .expect("diff cached");
        assert!(
            String::from_utf8_lossy(&staged_after_refusal.stdout)
                .trim()
                .is_empty(),
            "refused filter=unset path must not mutate index"
        );

        let exempt_res = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(repo.path()),
            paths: vec!["b.exempt".to_string(), "keep.override".to_string()],
            dry_run: false,
        })
        .expect("explicit -filter exemption must still be allowed even when driver unset exists");
        assert!(exempt_res.staged);

        // Also verify `filter=unspecified` against a configured `[filter "unspecified"]`
        // driver is refused while an ordinary untagged file remains allowed, and that
        // index fallback works when a tracked `.gitattributes` is deleted from the worktree.
        run(
            repo.path(),
            &["config", "filter.unspecified.clean", "tr a-z A-Z"],
        );
        fs::write(
            repo.path().join(".gitattributes"),
            "*.u filter=unspecified\n*.exempt -filter\n",
        )
        .expect("write unspecified attrs");
        run(repo.path(), &["add", ".gitattributes"]);
        fs::remove_file(repo.path().join(".gitattributes")).expect("delete worktree attrs");
        fs::write(repo.path().join("x.u"), "hi\n").expect("write x.u");
        fs::write(repo.path().join("plain.txt"), "ok\n").expect("write plain");

        let unspec_err = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(repo.path()),
            paths: vec!["x.u".to_string()],
            dry_run: false,
        })
        .expect_err(
            "filter=unspecified from index .gitattributes must be refused when driver exists",
        );
        assert!(unspec_err.contains("filter=unspecified"), "{unspec_err}");

        let plain_res = git_stage(CodingGitStageRequest {
            workspace_root: path_to_string(repo.path()),
            paths: vec!["plain.txt".to_string()],
            dry_run: false,
        })
        .expect("ordinary untagged file must still be staged even when driver unspecified exists");
        assert!(plain_res.staged);
    }

    #[test]
    fn global_attributes_file_handles_relative_paths_and_trailing_spaces() {
        let repo = init_repo();
        let global_dir = tempfile::tempdir().expect("global dir");

        // 1. Relative `core.attributesFile` resolves relative to repository root.
        fs::write(repo.path().join("rel.attrs"), "*.rel filter=relclean\n")
            .expect("write rel attrs");
        let rel_cfg = global_dir.path().join("rel.gitconfig");
        fs::write(&rel_cfg, "[core]\n\tattributesFile = rel.attrs\n").expect("write rel cfg");
        fs::write(repo.path().join("item.rel"), "secret\n").expect("write item.rel");

        let rel_err = reject_disabled_filters_for_stage_with_global_config(
            repo.path(),
            &["item.rel".to_string()],
            Some(&rel_cfg),
        )
        .expect_err("relative core.attributesFile must resolve against repository root");
        assert!(rel_err.contains("relclean"), "{rel_err}");

        // 2. Quoted path with trailing space in `core.attributesFile` is preserved verbatim (Unix).
        #[cfg(unix)]
        {
            let spaced_attrs = global_dir.path().join("attrs ");
            fs::write(&spaced_attrs, "*.sp filter=spaceclean\n").expect("write spaced attrs");
            let sp_cfg = global_dir.path().join("sp.gitconfig");
            fs::write(
                &sp_cfg,
                format!(
                    "[core]\n\tattributesFile = \"{}\"\n",
                    path_to_string(&spaced_attrs)
                ),
            )
            .expect("write sp cfg");
            fs::write(repo.path().join("doc.sp"), "hello\n").expect("write doc.sp");

            let sp_err = reject_disabled_filters_for_stage_with_global_config(
                repo.path(),
                &["doc.sp".to_string()],
                Some(&sp_cfg),
            )
            .expect_err("quoted trailing-space core.attributesFile must be honored");
            assert!(sp_err.contains("spaceclean"), "{sp_err}");
        }
    }

    #[test]
    fn reject_outgoing_lfs_push_ignores_info_attributes_overrides() {
        let bare = tempfile::tempdir().expect("bare");
        run(bare.path(), &["init", "--bare", "-q"]);
        let repo = init_repo();
        run(
            repo.path(),
            &["remote", "add", "origin", &path_to_string(bare.path())],
        );
        run(repo.path(), &["push", "-q", "-u", "origin", "HEAD"]);

        fs::write(repo.path().join("README.txt"), "hello world\n").expect("write readme");
        run(repo.path(), &["add", "README.txt"]);
        run(repo.path(), &["commit", "-qm", "ordinary readme"]);

        // Local `.git/info/attributes` override must NOT trigger a false positive
        // against the committed tree.
        let info_dir = repo.path().join(".git").join("info");
        fs::create_dir_all(&info_dir).expect("mkdir info");
        fs::write(info_dir.join("attributes"), "*.txt filter=lfs\n").expect("write info attrs");

        reject_outgoing_lfs_push(repo.path(), "origin", None)
            .expect("local info/attributes must not alter committed-tree LFS check");
    }

    #[test]
    fn committed_tree_lfs_evaluator_matches_only_changed_paths() {
        let bare = tempfile::tempdir().expect("bare");
        run(bare.path(), &["init", "--bare", "-q"]);
        let repo = init_repo();
        run(
            repo.path(),
            &["remote", "add", "origin", &path_to_string(bare.path())],
        );
        fs::write(repo.path().join(".gitattributes"), "*.bin filter=lfs\n").expect("write attrs");
        run(repo.path(), &["add", ".gitattributes"]);
        run(repo.path(), &["commit", "-qm", "commit lfs gitattributes"]);
        run(repo.path(), &["push", "-q", "-u", "origin", "HEAD"]);

        // Commit changing ONLY README.txt in an LFS-enabled repo must pass.
        fs::write(repo.path().join("README.txt"), "docs update\n").expect("write readme");
        run(repo.path(), &["add", "README.txt"]);
        run(repo.path(), &["commit", "-qm", "readme only"]);
        reject_outgoing_lfs_push(repo.path(), "origin", None)
            .expect("README-only commit in an LFS-enabled repo must be allowed");

        // Commit adding a matching `.bin` file must be refused.
        fs::write(repo.path().join("weights.bin"), b"\x01\x02\x03").expect("write bin");
        run(repo.path(), &["add", "weights.bin"]);
        run(repo.path(), &["commit", "-qm", "add matching bin"]);
        let err = reject_outgoing_lfs_push(repo.path(), "origin", None)
            .expect_err("outgoing commit touching *.bin under filter=lfs must be refused");
        assert!(err.contains("Git LFS"), "{err}");

        // Differential fidelity checks against native Git semantics:
        // POSIX character classes `[[:digit:]]`, macro `[attr]pack` with `-pack`
        // (must NOT unset direct `*.bin filter=lfs`), and `core.ignoreCase`.
        fs::write(
            repo.path().join(".gitattributes"),
            "[attr]pack filter=lfs\n*.bin filter=lfs\n[[:digit:]].raw filter=lfs\nspecial.bin -pack\n",
        )
        .expect("write rich attrs");
        run(repo.path(), &["add", ".gitattributes"]);
        run(repo.path(), &["commit", "-qm", "rich gitattributes"]);
        let rich_oid = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("rev-parse rich")
                .stdout,
        )
        .trim()
        .to_string();

        let posix_set: BTreeSet<Vec<u8>> = [b"1.raw".to_vec()].into_iter().collect();
        assert!(
            committed_tree_paths_match_lfs_filter(repo.path(), &rich_oid, &posix_set)
                .expect("posix check"),
            "POSIX class [[:digit:]].raw must match 1.raw"
        );

        let macro_set: BTreeSet<Vec<u8>> = [b"special.bin".to_vec()].into_iter().collect();
        assert!(
            committed_tree_paths_match_lfs_filter(repo.path(), &rich_oid, &macro_set)
                .expect("macro check"),
            "-pack must NOT clear a direct *.bin filter=lfs rule"
        );

        let upper_set: BTreeSet<Vec<u8>> = [b"WEIGHTS.BIN".to_vec()].into_iter().collect();
        run(repo.path(), &["config", "core.ignoreCase", "true"]);
        assert!(
            committed_tree_paths_match_lfs_filter(repo.path(), &rich_oid, &upper_set)
                .expect("ignoreCase=true check"),
            "WEIGHTS.BIN must match *.bin when core.ignoreCase=true"
        );
        run(repo.path(), &["config", "core.ignoreCase", "false"]);
        assert!(
            !committed_tree_paths_match_lfs_filter(repo.path(), &rich_oid, &upper_set)
                .expect("ignoreCase=false check"),
            "WEIGHTS.BIN must NOT match *.bin when core.ignoreCase=false"
        );
    }

    #[test]
    fn reject_outgoing_lfs_push_does_not_trust_fetch_tracking_ref_when_pushurl_differs() {
        let fetch_bare = tempfile::tempdir().expect("fetch bare");
        let push_bare = tempfile::tempdir().expect("push bare");
        run(fetch_bare.path(), &["init", "--bare", "-q"]);
        run(push_bare.path(), &["init", "--bare", "-q"]);

        let repo = init_repo();
        run(
            repo.path(),
            &[
                "remote",
                "add",
                "origin",
                &path_to_string(fetch_bare.path()),
            ],
        );
        let lfs_pointer = concat!(
            "version https://git-lfs.github.com/spec/v1\n",
            "oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n",
            "size 512\n"
        );
        fs::write(repo.path().join("asset.bin"), lfs_pointer).expect("write pointer");
        run(repo.path(), &["add", "asset.bin"]);
        run(repo.path(), &["commit", "-qm", "lfs pointer commit"]);
        // Push the LFS commit to fetch_bare so refs/remotes/origin/<branch> == HEAD.
        run(repo.path(), &["push", "-q", "-u", "origin", "HEAD"]);

        // Now point remote.origin.pushurl at a separate, empty push repository.
        run(
            repo.path(),
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                &path_to_string(push_bare.path()),
            ],
        );
        let err = reject_outgoing_lfs_push(repo.path(), "origin", None).expect_err(
            "fetch-side tracking ref must NOT hide LFS history from a separate empty pushurl",
        );
        assert!(err.contains("Git LFS"), "{err}");
    }

    #[test]
    fn reject_outgoing_lfs_push_treats_equivalent_https_and_ssh_github_urls_as_same_destination() {
        let repo = init_repo();
        let lfs_pointer = concat!(
            "version https://git-lfs.github.com/spec/v1\n",
            "oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n",
            "size 512\n"
        );
        fs::write(repo.path().join("asset.bin"), lfs_pointer).expect("write pointer");
        run(repo.path(), &["add", "asset.bin"]);
        run(repo.path(), &["commit", "-qm", "already pushed lfs"]);
        let lfs_oid = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .trim()
        .to_string();

        let branch = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["symbolic-ref", "--short", "HEAD"])
                .output()
                .expect("branch")
                .stdout,
        )
        .trim()
        .to_string();

        // Configure fetch=HTTPS, push=SSH for the exact same GitHub repository,
        // and place the remote tracking ref at the already-pushed LFS commit.
        run(
            repo.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/axpdev-lab/aeroftp.git",
            ],
        );
        run(
            repo.path(),
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "git@github.com:axpdev-lab/aeroftp.git",
            ],
        );
        run(
            repo.path(),
            &[
                "update-ref",
                &format!("refs/remotes/origin/{branch}"),
                &lfs_oid,
            ],
        );

        // Add a new plain commit on top of the already-pushed LFS commit.
        fs::write(repo.path().join("notes.txt"), "plain followup\n").expect("write notes");
        run(repo.path(), &["add", "notes.txt"]);
        run(repo.path(), &["commit", "-qm", "plain after pushed lfs"]);

        assert!(
            remote_fetch_and_push_destinations_match(repo.path(), "origin", None, None)
                .expect("match check"),
            "HTTPS fetch and SSH push to the same GitHub repo must be recognized as equivalent"
        );
        reject_outgoing_lfs_push(repo.path(), "origin", Some(&branch))
            .expect("plain commit after already-pushed LFS must pass on equivalent HTTPS/SSH URLs");

        // Confirmed push-destination base: EmptyDestination must refuse even when
        // local tracking refs claim the LFS commit was pushed, while ConfirmedTip
        // matching `lfs_oid` allows the new plain commit.
        let head_oid = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("head oid")
                .stdout,
        )
        .trim()
        .to_string();
        let empty_err = reject_outgoing_lfs_push_for_commit(
            repo.path(),
            "origin",
            Some(&branch),
            &head_oid,
            PushHistoryBase::EmptyDestination,
        )
        .expect_err(
            "EmptyDestination must ignore stale local tracking refs and refuse LFS history",
        );
        assert!(empty_err.contains("Git LFS"), "{empty_err}");

        reject_outgoing_lfs_push_for_commit(
            repo.path(),
            "origin",
            Some(&branch),
            &head_oid,
            PushHistoryBase::ConfirmedTip(&lfs_oid),
        )
        .expect("ConfirmedTip at already-pushed LFS commit must allow new plain commit");

        // Typed canonical destination guards:
        assert_ne!(
            CanonicalGitDestination::parse("https://evil.com/x@github.com/axpdev-lab/aeroftp.git"),
            CanonicalGitDestination::parse("https://github.com/axpdev-lab/aeroftp.git"),
            "@ in URL path must never spoof github.com authority"
        );
        assert_ne!(
            CanonicalGitDestination::parse("/tmp/repo"),
            CanonicalGitDestination::parse("/tmp/repo.git"),
            "local filesystem paths differing by .git must stay distinct"
        );
        assert_ne!(
            CanonicalGitDestination::parse("github.com/axpdev-lab/aeroftp"),
            CanonicalGitDestination::parse("https://github.com/axpdev-lab/aeroftp.git"),
            "local path must never equal typed GitHub destination"
        );

        // Changing pushurl to a different GitHub repo must NOT be equivalent and must refuse.
        run(
            repo.path(),
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "git@github.com:other-owner/other-repo.git",
            ],
        );
        assert!(
            !remote_fetch_and_push_destinations_match(repo.path(), "origin", None, None)
                .expect("mismatch check"),
            "different push destination must not qualify as equivalent"
        );
        let err = reject_outgoing_lfs_push(repo.path(), "origin", Some(&branch)).expect_err(
            "different push destination must trigger full scan and refuse LFS ancestor",
        );
        assert!(err.contains("Git LFS"), "{err}");
    }

    #[test]
    fn reject_outgoing_lfs_push_ignores_git_replace_objects() {
        let bare = tempfile::tempdir().expect("bare");
        run(bare.path(), &["init", "--bare", "-q"]);
        let repo = init_repo();
        run(
            repo.path(),
            &["remote", "add", "origin", &path_to_string(bare.path())],
        );
        run(repo.path(), &["push", "-q", "-u", "origin", "HEAD"]);

        // Create a plain replacement commit on a side branch.
        run(repo.path(), &["checkout", "-q", "-b", "decoy"]);
        fs::write(repo.path().join("decoy.txt"), "plain\n").expect("write decoy");
        run(repo.path(), &["add", "decoy.txt"]);
        run(repo.path(), &["commit", "-qm", "plain decoy"]);
        let decoy_oid = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("decoy oid")
                .stdout,
        )
        .trim()
        .to_string();

        // Return to the original branch and commit an LFS pointer.
        run(repo.path(), &["checkout", "-q", "-"]);
        let lfs_pointer = concat!(
            "version https://git-lfs.github.com/spec/v1\n",
            "oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n",
            "size 777\n"
        );
        fs::write(repo.path().join("secret.bin"), lfs_pointer).expect("write lfs");
        run(repo.path(), &["add", "secret.bin"]);
        run(repo.path(), &["commit", "-qm", "real lfs commit"]);
        let lfs_oid = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("lfs oid")
                .stdout,
        )
        .trim()
        .to_string();

        // Forge `refs/replace/<lfs_oid>` pointing to the plain decoy commit.
        run(
            repo.path(),
            &["update-ref", &format!("refs/replace/{lfs_oid}"), &decoy_oid],
        );

        let err = reject_outgoing_lfs_push_for_commit(
            repo.path(),
            "origin",
            None,
            &lfs_oid,
            PushHistoryBase::LocalTrackingIfEquivalent,
        )
        .expect_err("refs/replace must never hide an LFS commit from preflight");
        assert!(err.contains("Git LFS"), "{err}");

        // Ordinary plain commit without LFS must still pass.
        reject_outgoing_lfs_push_for_commit(
            repo.path(),
            "origin",
            None,
            &decoy_oid,
            PushHistoryBase::LocalTrackingIfEquivalent,
        )
        .expect("ordinary plain commit must still pass");
    }

    #[test]
    fn reject_unsafe_repo_push_config_redacts_credential_bearing_subsections() {
        let repo = init_repo();
        let secret_token = "SYNTHETIC_SECRET_TOKEN_987654321";
        let key = format!(
            "credential.{}.helper",
            credential_url(secret_token, "github.com")
        );
        run(repo.path(), &["config", &key, "!echo pwn"]);

        let err = reject_unsafe_repo_push_config(repo.path())
            .expect_err("credential subsection helper must be refused");
        assert!(
            !err.contains(secret_token),
            "credential-bearing subsection token must never appear in error: {err}"
        );
        assert!(
            err.contains("credential.*.helper"),
            "error should report redacted key category: {err}"
        );
    }

    #[test]
    fn git_commit_preserves_role_specific_local_identity_over_global_defaults() {
        let repo = tempfile::tempdir().expect("repo");
        run(repo.path(), &["init", "-q"]);
        run(
            repo.path(),
            &["config", "author.email", "repo-author@example.test"],
        );
        fs::write(repo.path().join("note.txt"), "hello\n").expect("write note");
        run(repo.path(), &["add", "note.txt"]);

        let global_dir = tempfile::tempdir().expect("global");
        let global_cfg = global_dir.path().join("global.gitconfig");
        fs::write(
            &global_cfg,
            "[user]\n\tname = Global User\n\temail = global@example.test\n",
        )
        .expect("write global cfg");

        let resolved_env =
            resolve_commit_identity_env_with_env(repo.path(), Some(&global_cfg), |_| None);
        let env_pairs: Vec<(&str, &str)> = resolved_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let out = run_isolated_git_output_with_env(
            repo.path(),
            &str_git_args(["commit", "--no-verify", "--no-gpg-sign", "-m", "role test"]),
            &env_pairs,
        )
        .expect("run isolated commit");
        assert!(
            out.status.success(),
            "commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let meta = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["show", "-s", "--format=%an|%ae|%cn|%ce", "HEAD"])
                .output()
                .expect("show head")
                .stdout,
        )
        .trim()
        .to_string();
        assert_eq!(
            meta, "Global User|repo-author@example.test|Global User|global@example.test",
            "local author.email must be preserved while missing committer/name fall back to global"
        );

        // Inverse precedence case: local `user.email` + global `author.email`.
        // Per Git semantics, global role-specific `author.email` takes precedence
        // over local generic `user.email`, while committer keeps local `user.email`.
        let repo2 = tempfile::tempdir().expect("repo2");
        run(repo2.path(), &["init", "-q"]);
        run(
            repo2.path(),
            &["config", "user.email", "local-user@example.test"],
        );
        fs::write(repo2.path().join("note2.txt"), "hello2\n").expect("write note2");
        run(repo2.path(), &["add", "note2.txt"]);

        let global_cfg2 = global_dir.path().join("global2.gitconfig");
        fs::write(
            &global_cfg2,
            "[author]\n\temail = global-author@example.test\n[user]\n\tname = Global User\n\temail = global-user@example.test\n",
        )
        .expect("write global cfg2");

        let resolved_env2 =
            resolve_commit_identity_env_with_env(repo2.path(), Some(&global_cfg2), |_| None);
        let env_pairs2: Vec<(&str, &str)> = resolved_env2
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let out2 = run_isolated_git_output_with_env(
            repo2.path(),
            &str_git_args([
                "commit",
                "--no-verify",
                "--no-gpg-sign",
                "-m",
                "inverse role test",
            ]),
            &env_pairs2,
        )
        .expect("run isolated commit 2");
        assert!(
            out2.status.success(),
            "commit 2 failed: {}",
            String::from_utf8_lossy(&out2.stderr)
        );

        let meta2 = String::from_utf8_lossy(
            &test_git_cmd(repo2.path())
                .args(["show", "-s", "--format=%an|%ae|%cn|%ce", "HEAD"])
                .output()
                .expect("show head 2")
                .stdout,
        )
        .trim()
        .to_string();
        assert_eq!(
            meta2, "Global User|global-author@example.test|Global User|local-user@example.test",
            "global author.email must beat local user.email while committer keeps local user.email"
        );

        assert_eq!(
            sanitize_git_error_urls(&format!(
                "fatal: unable to access '{}'",
                credential_url("TOPSECRET", "github.com/a/b.git/")
            )),
            "fatal: unable to access 'https://***@github.com/a/b.git/'"
        );
    }

    /// A repository role key set to an empty value overrides the global role
    /// key, as in Git: the commit falls back to `user.email`, never to the
    /// global `author.email` / `committer.email`. The isolated commit records
    /// the same identity an ordinary `git commit` records with the same config.
    #[test]
    fn git_commit_does_not_restore_a_global_role_identity_cleared_by_local_config() {
        let global_dir = tempfile::tempdir().expect("global");
        let global_cfg = global_dir.path().join("global.gitconfig");
        fs::write(
            &global_cfg,
            "[author]\n\temail = global-author@example.test\n[committer]\n\temail = global-committer@example.test\n[user]\n\tname = Global User\n\temail = global-user@example.test\n",
        )
        .expect("write global cfg");

        let identity_of = |repo: &Path| {
            String::from_utf8_lossy(
                &test_git_cmd(repo)
                    .args(["show", "-s", "--format=%an|%ae|%cn|%ce", "HEAD"])
                    .output()
                    .expect("show head")
                    .stdout,
            )
            .trim()
            .to_string()
        };
        let prepare = || {
            let repo = tempfile::tempdir().expect("repo");
            run(repo.path(), &["init", "-q"]);
            run(repo.path(), &["config", "author.email", ""]);
            run(repo.path(), &["config", "committer.email", ""]);
            fs::write(repo.path().join("note.txt"), "hello\n").expect("write note");
            run(repo.path(), &["add", "note.txt"]);
            repo
        };

        // Ordinary Git, reading the same global config.
        let plain = prepare();
        let out = test_git_cmd(plain.path())
            .env("GIT_CONFIG_GLOBAL", &global_cfg)
            .args([
                "commit",
                "-q",
                "--no-verify",
                "--no-gpg-sign",
                "-m",
                "plain",
            ])
            .output()
            .expect("plain commit");
        assert!(
            out.status.success(),
            "plain commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // The isolated commit with the identity the resolver passes on.
        let isolated = prepare();
        let resolved_env =
            resolve_commit_identity_env_with_env(isolated.path(), Some(&global_cfg), |_| None);
        let env_pairs: Vec<(&str, &str)> = resolved_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let out = run_isolated_git_output_with_env(
            isolated.path(),
            &str_git_args(["commit", "--no-verify", "--no-gpg-sign", "-m", "isolated"]),
            &env_pairs,
        )
        .expect("run isolated commit");
        assert!(
            out.status.success(),
            "isolated commit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let expected = "Global User|global-user@example.test|Global User|global-user@example.test";
        assert_eq!(identity_of(plain.path()), expected, "ordinary Git");
        assert_eq!(identity_of(isolated.path()), expected, "isolated commit");
    }

    fn staged_blob_bytes(repo: &Path, path: &str) -> Vec<u8> {
        let out = test_git_cmd(repo)
            .args(["cat-file", "blob", &format!(":{path}")])
            .output()
            .expect("cat-file staged blob");
        assert!(
            out.status.success(),
            "cat-file :{path} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn has_private_index_leftovers(repo: &Path) -> bool {
        fs::read_dir(repo.join(".git"))
            .expect("read .git")
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("index.aeroftp-")
            })
    }

    /// Saving a repository `.gitattributes` rule that requires a filter
    /// between preflight and `git add` must still refuse, leaving the real
    /// index unchanged and no temporary index file behind; saving a harmless
    /// non-filter attribute (`text`) succeeds with the same blob Git stages.
    #[test]
    fn git_stage_refuses_a_filter_rule_saved_after_the_preflight() {
        let repo = init_repo();
        run(repo.path(), &["config", "filter.x.clean", "tr a-z A-Z"]);
        fs::write(repo.path().join("a.txt"), "hello\r\n").expect("write a.txt");

        let index_before = fs::read(repo.path().join(".git").join("index")).expect("index before");
        let repo_root = repo.path().to_path_buf();
        let write_filter_rule = move || {
            fs::write(repo_root.join(".gitattributes"), "a.txt filter=x\n")
                .expect("write late .gitattributes");
        };
        let overrides = SourceOverrides {
            after_preflight: Some(&write_filter_rule),
            ..hermetic_sources()
        };
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["a.txt".to_string()],
                dry_run: false,
            },
            overrides,
        )
        .expect_err("late filter rule must refuse");
        assert!(err.contains("a.txt (filter=x)"), "{err}");
        assert_eq!(
            fs::read(repo.path().join(".git").join("index")).expect("index after"),
            index_before,
            "real index must be unchanged"
        );
        assert!(
            !has_private_index_leftovers(repo.path()),
            "private index file must be removed"
        );
        let cached = test_git_cmd(repo.path())
            .args(["diff", "--cached", "--name-only"])
            .output()
            .expect("diff cached");
        assert!(cached.stdout.is_empty(), "nothing must be staged");

        // Control: a non-filter rule saved after preflight succeeds and matches
        // what plain `git add` stages.
        fs::remove_file(repo.path().join(".gitattributes")).expect("remove attrs");
        let repo_root_ctrl = repo.path().to_path_buf();
        let write_text_rule = move || {
            fs::write(repo_root_ctrl.join(".gitattributes"), "a.txt text\n")
                .expect("write text .gitattributes");
        };
        let ctrl_overrides = SourceOverrides {
            after_preflight: Some(&write_text_rule),
            ..hermetic_sources()
        };
        git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["a.txt".to_string()],
                dry_run: false,
            },
            ctrl_overrides,
        )
        .expect("non-filter late rule must stage");
        assert!(!has_private_index_leftovers(repo.path()));

        let twin = init_repo();
        fs::write(twin.path().join(".gitattributes"), "a.txt text\n").expect("twin attrs");
        fs::write(twin.path().join("a.txt"), "hello\r\n").expect("twin a.txt");
        let twin_add = bare_test_git(twin.path())
            .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("XDG_CONFIG_HOME", twin.path())
            .args(["add", "a.txt"])
            .output()
            .expect("twin add");
        assert!(twin_add.status.success());
        assert_eq!(
            staged_blob_bytes(repo.path(), "a.txt"),
            staged_blob_bytes(twin.path(), "a.txt")
        );
    }

    /// Installing into the real index uses Git's own `index.lock`: when
    /// another process holds the lock, staging fails cleanly, preserves the
    /// lock file and the real index, and removes the private index.
    #[test]
    fn git_stage_refuses_when_the_index_is_locked() {
        let repo = init_repo();
        fs::write(repo.path().join("a.txt"), "hello\n").expect("write a.txt");
        let index_before = fs::read(repo.path().join(".git").join("index")).expect("index before");
        let lock_path = repo.path().join(".git").join("index.lock");
        let lock_for_hook = lock_path.clone();
        let create_lock = move || {
            fs::write(&lock_for_hook, "held\n").expect("create index.lock");
        };
        let overrides = SourceOverrides {
            after_preflight: Some(&create_lock),
            ..hermetic_sources()
        };
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["a.txt".to_string()],
                dry_run: false,
            },
            overrides,
        )
        .expect_err("locked index must fail");
        assert!(!err.is_empty());
        assert!(
            lock_path.exists(),
            "existing index.lock must not be removed"
        );
        assert_eq!(
            fs::read(repo.path().join(".git").join("index")).expect("index after"),
            index_before
        );
        assert!(!has_private_index_leftovers(repo.path()));
    }

    /// Copying only the changed entries via `update-index --index-info`
    /// preserves concurrent index updates made to unrelated paths between
    /// the private add and installation.
    #[test]
    fn git_stage_preserves_concurrent_index_updates_on_other_paths() {
        let repo = init_repo();
        fs::write(repo.path().join("a.txt"), "aaa\n").expect("write a.txt");
        fs::write(repo.path().join("other.txt"), "bbb\n").expect("write other.txt");
        let repo_root = repo.path().to_path_buf();
        let stage_other = move || {
            let out = test_git_cmd(&repo_root)
                .args(["add", "other.txt"])
                .output()
                .expect("concurrent add");
            assert!(out.status.success());
        };
        let overrides = SourceOverrides {
            before_install: Some(&stage_other),
            ..hermetic_sources()
        };
        git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["a.txt".to_string()],
                dry_run: false,
            },
            overrides,
        )
        .expect("stage must succeed");
        let cached = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["diff", "--cached", "--name-only"])
                .output()
                .expect("diff cached")
                .stdout,
        )
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
        assert_eq!(cached, vec!["a.txt", "other.txt"]);
    }

    /// A file appearing inside a selected directory after preflight is checked
    /// against its filter rules before the real index changes; unfiltered
    /// late files and tracked deletions stage normally.
    #[test]
    fn git_stage_checks_files_that_appear_after_the_preflight() {
        let repo = init_repo();
        run(repo.path(), &["config", "filter.x.clean", "tr a-z A-Z"]);
        fs::write(repo.path().join(".gitattributes"), "*.bin filter=x\n").expect("write attrs");
        fs::create_dir_all(repo.path().join("dir")).expect("mkdir dir");
        fs::write(repo.path().join("dir/a.txt"), "v1\n").expect("write a.txt");
        fs::write(repo.path().join("dir/old.txt"), "old\n").expect("write old.txt");
        run(repo.path(), &["add", ".gitattributes", "dir"]);
        run(repo.path(), &["commit", "-m", "dir fixture"]);

        fs::remove_file(repo.path().join("dir/old.txt")).expect("delete old.txt");
        fs::write(repo.path().join("dir/a.txt"), "v2\n").expect("modify a.txt");
        let index_before = fs::read(repo.path().join(".git").join("index")).expect("index before");

        let repo_root = repo.path().to_path_buf();
        let add_late_bin = move || {
            fs::write(repo_root.join("dir/late.bin"), "late\n").expect("write late.bin");
        };
        let overrides = SourceOverrides {
            after_preflight: Some(&add_late_bin),
            ..hermetic_sources()
        };
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["dir".to_string()],
                dry_run: false,
            },
            overrides,
        )
        .expect_err("late filtered file must refuse");
        assert!(err.contains("dir/late.bin (filter=x)"), "{err}");
        assert_eq!(
            fs::read(repo.path().join(".git").join("index")).expect("index after"),
            index_before
        );
        fs::remove_file(repo.path().join("dir/late.bin")).expect("remove late.bin");

        // Control: an unfiltered late file stages alongside modifications and
        // tracked deletions.
        let repo_root_ctrl = repo.path().to_path_buf();
        let add_late_txt = move || {
            fs::write(repo_root_ctrl.join("dir/late.txt"), "ok\n").expect("write late.txt");
        };
        let ctrl_overrides = SourceOverrides {
            after_preflight: Some(&add_late_txt),
            ..hermetic_sources()
        };
        git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["dir".to_string()],
                dry_run: false,
            },
            ctrl_overrides,
        )
        .expect("unfiltered late file must stage");
        let status = String::from_utf8_lossy(
            &test_git_cmd(repo.path())
                .args(["diff", "--cached", "--name-status"])
                .output()
                .expect("diff cached")
                .stdout,
        )
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
        assert_eq!(
            status,
            vec!["M\tdir/a.txt", "A\tdir/late.txt", "D\tdir/old.txt"]
        );
    }

    /// A literal path that did not exist at preflight and becomes a directory
    /// holding a filtered file before add is still checked and refused.
    #[test]
    fn git_stage_checks_a_literal_that_became_a_directory() {
        let repo = init_repo();
        run(repo.path(), &["config", "filter.x.clean", "tr a-z A-Z"]);
        fs::write(repo.path().join(".gitattributes"), "*.bin filter=x\n").expect("write attrs");
        run(repo.path(), &["add", ".gitattributes"]);
        run(repo.path(), &["commit", "-m", "attrs"]);

        let index_before = fs::read(repo.path().join(".git").join("index")).expect("index before");
        let repo_root = repo.path().to_path_buf();
        let make_newdir = move || {
            fs::create_dir_all(repo_root.join("newdir")).expect("mkdir newdir");
            fs::write(repo_root.join("newdir/s.bin"), "secret\n").expect("write s.bin");
        };
        let overrides = SourceOverrides {
            after_preflight: Some(&make_newdir),
            ..hermetic_sources()
        };
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["newdir".to_string()],
                dry_run: false,
            },
            overrides,
        )
        .expect_err("late directory with filtered file must refuse");
        assert!(err.contains("newdir/s.bin (filter=x)"), "{err}");
        assert_eq!(
            fs::read(repo.path().join(".git").join("index")).expect("index after"),
            index_before
        );
    }

    /// Joining outside attribute sources with `\r\n` preserves a terminal CR
    /// at EOF of the first source when Git reads the joined file.
    #[test]
    fn attributes_snapshot_bytes_keeps_each_source_line_intact() {
        assert_eq!(
            attributes_snapshot_bytes(vec![b"x\r".to_vec(), b"y\n".to_vec()]).expect("cr join"),
            b"x\r\r\ny\n"
        );
        assert_eq!(
            attributes_snapshot_bytes(vec![b"x".to_vec(), b"y".to_vec()]).expect("plain join"),
            b"x\r\ny"
        );
    }

    /// A 2047-byte `text eol=lf` rule followed by a terminal CR at EOF is
    /// ignored by Git standalone (>= 2048 bytes); joining a second outside
    /// source must keep the exact same staged index bytes across endings and
    /// line-length boundaries.
    #[test]
    fn outside_snapshot_keeps_a_terminal_cr_line_as_git_reads_it() {
        let dir = tempfile::tempdir().expect("dir");
        let global_cfg = dir.path().join("global.gitconfig");
        let system_cfg = dir.path().join("system.gitconfig");
        let global_attrs = dir.path().join("global.gitattributes");
        fs::write(&system_cfg, "").expect("system cfg");
        fs::write(&global_attrs, "# second\n").expect("global attrs");
        fs::write(
            &global_cfg,
            format!(
                "[core]\n\tattributesFile = {}\n",
                global_attrs.to_string_lossy().replace('\\', "/")
            ),
        )
        .expect("global cfg");

        let prefix = b"crlf.txt ";
        let suffix = b"text eol=lf";
        for &body_len in &[2046usize, 2047, 2048] {
            let pad = body_len - prefix.len() - suffix.len();
            for ending in [&b""[..], b"\r", b"\r\r", b"\n", b"\r\n"] {
                let mut rule = Vec::with_capacity(body_len + ending.len());
                rule.extend_from_slice(prefix);
                rule.resize(prefix.len() + pad, b' ');
                rule.extend_from_slice(suffix);
                rule.extend_from_slice(ending);

                let sys_attrs = dir.path().join("system.gitattributes");
                fs::write(&sys_attrs, &rule).expect("write sys attrs");

                let repo = init_repo();
                fs::write(repo.path().join("crlf.txt"), b"a\r\nb\r\n").expect("write crlf");
                git_stage_with_sources(
                    CodingGitStageRequest {
                        workspace_root: repo.path().to_string_lossy().into_owned(),
                        paths: vec!["crlf.txt".to_string()],
                        dry_run: false,
                    },
                    sources(&global_cfg, &system_cfg, Some(&sys_attrs)),
                )
                .expect("stage crlf.txt");

                let twin = init_repo();
                fs::write(twin.path().join("crlf.txt"), b"a\r\nb\r\n").expect("twin crlf");
                let mut attr_opt = OsString::from("core.attributesFile=");
                attr_opt.push(sys_attrs.as_os_str());
                let out = bare_test_git(twin.path())
                    .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_ATTR_NOSYSTEM", "1")
                    .env("XDG_CONFIG_HOME", twin.path())
                    .arg("-c")
                    .arg(attr_opt)
                    .args(["add", "crlf.txt"])
                    .output()
                    .expect("twin add");
                assert!(out.status.success());

                let got = staged_blob_bytes(repo.path(), "crlf.txt");
                let expected = staged_blob_bytes(twin.path(), "crlf.txt");
                assert_eq!(
                    got, expected,
                    "mismatch for body_len={body_len}, ending={ending:?}"
                );
                if body_len == 2047 && ending == b"\r" {
                    assert_eq!(got, b"a\r\nb\r\n", "2047+CR rule must stay ignored");
                }
            }
        }
    }

    /// Index-only `.gitattributes` blobs are mirrored into the scratch index
    /// so Git reads them with `read_attr_from_buf` (no BOM stripping): a
    /// BOM-prefixed `a.txt -filter` in the index alone does not match `a.txt`,
    /// so staging `a.txt` with a configured `unspecified` driver succeeds,
    /// while an index rule selecting that driver still refuses.
    #[test]
    fn git_stage_reads_an_index_only_gitattributes_as_a_blob() {
        let repo = init_repo();
        run(
            repo.path(),
            &["config", "filter.unspecified.clean", "tr a-z A-Z"],
        );
        let mut bom_unset = UTF8_BOM.to_vec();
        bom_unset.extend_from_slice(b"a.txt -filter\n");
        fs::write(repo.path().join(".gitattributes"), &bom_unset).expect("write attrs");
        run(repo.path(), &["add", ".gitattributes"]);
        run(repo.path(), &["commit", "-m", "index-only bom attrs"]);
        fs::remove_file(repo.path().join(".gitattributes")).expect("remove wt attrs");

        fs::write(repo.path().join("a.txt"), "hello\n").expect("write a.txt");
        git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["a.txt".to_string()],
                dry_run: false,
            },
            hermetic_sources(),
        )
        .expect("BOM index-only -filter must not falsely refuse");

        let twin = init_repo();
        run(
            twin.path(),
            &["config", "filter.unspecified.clean", "tr a-z A-Z"],
        );
        fs::write(twin.path().join(".gitattributes"), &bom_unset).expect("twin attrs");
        run(twin.path(), &["add", ".gitattributes"]);
        run(twin.path(), &["commit", "-m", "twin attrs"]);
        fs::remove_file(twin.path().join(".gitattributes")).expect("rm twin attrs");
        fs::write(twin.path().join("a.txt"), "hello\n").expect("twin a.txt");
        let twin_add = bare_test_git(twin.path())
            .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("XDG_CONFIG_HOME", twin.path())
            .args(["add", "a.txt"])
            .output()
            .expect("twin add");
        assert!(twin_add.status.success());
        assert_eq!(
            staged_blob_bytes(repo.path(), "a.txt"),
            staged_blob_bytes(twin.path(), "a.txt")
        );

        // Control: an index-only rule selecting the configured `unspecified`
        // driver must still refuse.
        fs::write(
            repo.path().join(".gitattributes"),
            "b.txt filter=unspecified\n",
        )
        .expect("write filter=unspecified");
        run(repo.path(), &["add", ".gitattributes"]);
        fs::remove_file(repo.path().join(".gitattributes")).expect("remove wt attrs again");
        fs::write(repo.path().join("b.txt"), "secret\n").expect("write b.txt");
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["b.txt".to_string()],
                dry_run: false,
            },
            hermetic_sources(),
        )
        .expect_err("index-only filter=unspecified must refuse");
        assert!(err.contains("b.txt (filter=unspecified)"), "{err}");
    }

    /// A root `sub/a.txt filter=unset` rule is NOT overridden by an index-only
    /// `sub/.gitattributes` whose `-filter` line starts with a BOM or reaches
    /// 2047 bytes + CRLF (buffer reader keeps both BOM and CR): staging must
    /// refuse instead of letting raw bytes bypass the filter. Without BOM/CR,
    /// the override applies and staging succeeds.
    #[test]
    fn git_stage_refuses_a_rule_an_index_only_bom_line_does_not_override() {
        // Buffer-reader rewrite unit check: BOM before a quoted pattern makes
        // the leading byte 0xEF instead of `"`, so `filter=unset` is a state
        // token in Buffer mode, while in File mode it sits inside the quoted
        // pattern.
        let mut quoted_bom = UTF8_BOM.to_vec();
        quoted_bom.extend_from_slice(b"\"x filter=unset y\" text\n");
        let buf_rewritten =
            rewrite_ambiguous_filter_tokens(&quoted_bom, AttrReader::Buffer).expect("buf rewrite");
        let file_rewritten =
            rewrite_ambiguous_filter_tokens(&quoted_bom, AttrReader::File).expect("file rewrite");
        assert!(
            buf_rewritten
                .windows(SENTINEL_UNSET_FILTER.len())
                .any(|w| w == SENTINEL_UNSET_FILTER.as_bytes()),
            "Buffer mode must rewrite filter=unset after BOM+quote"
        );
        assert!(
            !file_rewritten
                .windows(SENTINEL_UNSET_FILTER.len())
                .any(|w| w == SENTINEL_UNSET_FILTER.as_bytes()),
            "File mode strips BOM so quoted pattern keeps filter=unset literal"
        );

        let setup_repo = |sub_attrs: &[u8]| {
            let repo = init_repo();
            run(repo.path(), &["config", "filter.unset.clean", "tr a-z A-Z"]);
            fs::write(
                repo.path().join(".gitattributes"),
                "sub/a.txt filter=unset\n",
            )
            .expect("root attrs");
            fs::create_dir_all(repo.path().join("sub")).expect("mkdir sub");
            fs::write(repo.path().join("sub/.gitattributes"), sub_attrs).expect("sub attrs");
            run(
                repo.path(),
                &["add", ".gitattributes", "sub/.gitattributes"],
            );
            run(repo.path(), &["commit", "-m", "attrs"]);
            fs::remove_file(repo.path().join("sub/.gitattributes")).expect("rm wt sub attrs");
            fs::write(repo.path().join("sub/a.txt"), "hello\n").expect("write sub/a.txt");
            repo
        };

        // Case B: index-only BOM `-filter` does not override root `filter=unset`.
        let mut bom_sub = UTF8_BOM.to_vec();
        bom_sub.extend_from_slice(b"a.txt -filter\n");
        let repo_bom = setup_repo(&bom_sub);
        let index_before =
            fs::read(repo_bom.path().join(".git").join("index")).expect("index before");
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo_bom.path().to_string_lossy().into_owned(),
                paths: vec!["sub/a.txt".to_string()],
                dry_run: false,
            },
            hermetic_sources(),
        )
        .expect_err("BOM index-only -filter must not bypass root filter=unset");
        assert!(err.contains("sub/a.txt (filter=unset)"), "{err}");
        assert_eq!(
            fs::read(repo_bom.path().join(".git").join("index")).expect("index after"),
            index_before
        );

        // Case C: index-only 2047-byte `a.txt -filter` + CRLF is ignored by
        // `read_attr_from_buf` (2048 bytes with CR), so root `filter=unset` wins.
        let prefix = b"a.txt ";
        let suffix = b"-filter";
        let mut crlf_sub = Vec::with_capacity(2049);
        crlf_sub.extend_from_slice(prefix);
        crlf_sub.resize(2047 - suffix.len(), b' ');
        crlf_sub.extend_from_slice(suffix);
        crlf_sub.extend_from_slice(b"\r\n");
        let repo_cr = setup_repo(&crlf_sub);
        let err_cr = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo_cr.path().to_string_lossy().into_owned(),
                paths: vec!["sub/a.txt".to_string()],
                dry_run: false,
            },
            hermetic_sources(),
        )
        .expect_err("2047+CRLF index-only -filter must not bypass root filter=unset");
        assert!(err_cr.contains("sub/a.txt (filter=unset)"), "{err_cr}");

        // Control: plain index-only `a.txt -filter\n` genuinely overrides root
        // `filter=unset`, so staging succeeds with raw bytes matching Git.
        let repo_ctrl = setup_repo(b"a.txt -filter\n");
        git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo_ctrl.path().to_string_lossy().into_owned(),
                paths: vec!["sub/a.txt".to_string()],
                dry_run: false,
            },
            hermetic_sources(),
        )
        .expect("plain index-only -filter overrides root filter=unset");
        assert_eq!(staged_blob_bytes(repo_ctrl.path(), "sub/a.txt"), b"hello\n");
    }

    /// On Git before 2.42, the fallback must derive the system attributes
    /// directory from the lexical system config path (`--show-origin`), not
    /// the symlink-resolved target `--edit` passes to the editor.
    #[cfg(unix)]
    #[test]
    fn system_attributes_fallback_keeps_the_symlinked_config_directory() {
        let dir = tempfile::tempdir().expect("dir");
        let repo = init_repo();
        let etc_dir = dir.path().join("etc");
        let managed_dir = dir.path().join("managed");
        let regular_dir = dir.path().join("regular");
        fs::create_dir_all(&etc_dir).expect("mkdir etc");
        fs::create_dir_all(&managed_dir).expect("mkdir managed");
        fs::create_dir_all(&regular_dir).expect("mkdir regular");

        let managed_cfg = managed_dir.join("gitconfig");
        fs::write(&managed_cfg, "[core]\n\tautocrlf = false\n").expect("managed cfg");
        let symlink_cfg = etc_dir.join("gitconfig");
        std::os::unix::fs::symlink(&managed_cfg, &symlink_cfg).expect("symlink gitconfig");

        let resolved = system_attributes_beside_system_config_with(repo.path(), Some(&symlink_cfg))
            .expect("symlink fallback");
        assert_eq!(resolved, Some(etc_dir.join("gitattributes")));

        // Control: regular system config file yields its own directory.
        let regular_cfg = regular_dir.join("gitconfig");
        fs::write(&regular_cfg, "[core]\n\tautocrlf = false\n").expect("regular cfg");
        let resolved_regular =
            system_attributes_beside_system_config_with(repo.path(), Some(&regular_cfg))
                .expect("regular fallback");
        assert_eq!(resolved_regular, Some(regular_dir.join("gitattributes")));
    }

    /// The pre-2.42 system-attributes oracle refuses when Git's native reading
    /// disagrees with the snapshot, and accepts when both read the same rules.
    #[test]
    fn system_attributes_oracle_refuses_a_location_that_reads_differently() {
        let repo = init_repo();
        let (scratch, ignore_case) = init_scratch_attr_repo(repo.path()).expect("scratch");
        let dir = tempfile::tempdir().expect("dir");
        let file_x = dir.path().join("attrs-x");
        let file_y = dir.path().join("attrs-y");
        fs::write(&file_x, "a.txt filter=sysclean\n").expect("write x");
        fs::write(&file_y, "# empty\n").expect("write y");
        let stdin_paths = b"a.txt\0";

        let err = verify_system_attributes_oracle(
            scratch.path(),
            ignore_case.as_deref(),
            Some(&file_x),
            true,
            Some(&file_y),
            stdin_paths,
        )
        .expect_err("different attributes must refuse");
        assert!(
            err.contains("cannot establish where Git reads the system gitattributes"),
            "{err}"
        );

        verify_system_attributes_oracle(
            scratch.path(),
            ignore_case.as_deref(),
            Some(&file_x),
            true,
            Some(&file_x),
            stdin_paths,
        )
        .expect("identical attributes must succeed");
    }

    /// Every test spawn of `git` in `coding_git.rs` and `context_intelligence.rs`
    /// must go through the env-stripping helper (`bare_test_git` / `run_git`) so
    /// inherited `GIT_DIR` / `GIT_INDEX_FILE` / `GIT_WORK_TREE` never redirect a
    /// fixture command into another repository.
    #[test]
    fn test_git_helpers_do_not_use_bare_command_new_git() {
        let needle = concat!("Command::new(", "\"git\")");
        let coding_git_src = include_str!("coding_git.rs");
        let coding_git_count = coding_git_src.matches(needle).count();
        assert_eq!(
            coding_git_count, 1,
            "coding_git.rs must call {needle} only inside bare_test_git (found {coding_git_count})"
        );
        let context_intel_src = include_str!("context_intelligence.rs");
        let context_intel_count = context_intel_src.matches(needle).count();
        assert_eq!(
            context_intel_count, 1,
            "context_intelligence.rs must call {needle} only inside run_git (found {context_intel_count})"
        );
    }

    /// Runtime pin: even when the process exports bogus `GIT_DIR`,
    /// `GIT_INDEX_FILE`, and `GIT_WORK_TREE`, fixture setup and staging run
    /// inside the temporary repository and never create the bogus index file.
    #[test]
    fn fixture_git_ignores_inherited_repository_selectors() {
        let _env = crate::test_env::lock();
        struct RestoreEnv(Vec<(&'static str, Option<OsString>)>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (k, v) in &self.0 {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let bogus_dir = tempfile::tempdir().expect("bogus dir");
        let bogus_index = bogus_dir.path().join("bogus-index");
        let _restore = RestoreEnv(vec![
            ("GIT_DIR", std::env::var_os("GIT_DIR")),
            ("GIT_INDEX_FILE", std::env::var_os("GIT_INDEX_FILE")),
            ("GIT_WORK_TREE", std::env::var_os("GIT_WORK_TREE")),
        ]);
        std::env::set_var("GIT_DIR", "/nonexistent-aeroftp-git-dir");
        std::env::set_var("GIT_INDEX_FILE", &bogus_index);
        std::env::set_var("GIT_WORK_TREE", "/nonexistent-aeroftp-work-tree");

        let repo = init_repo();
        fs::write(repo.path().join("note.txt"), "hello\n").expect("write note");
        let staged = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["note.txt".to_string()],
                dry_run: false,
            },
            hermetic_sources(),
        )
        .expect("stage under inherited selectors");
        assert!(staged.staged);
        assert!(
            !bogus_index.exists(),
            "inherited GIT_INDEX_FILE must never be written by fixtures or staging"
        );
    }

    /// P1: If another process updates the real index for the SAME path between
    /// private staging and atomic installation (both for an add and for a
    /// removal), staging must refuse under `index.lock`, keep the concurrent
    /// staged content B intact, and leave no `.git/index.lock` or temp files.
    #[test]
    fn git_stage_refuses_concurrent_index_update_on_same_path() {
        // Case 1: AeroFTP prepares A on `a.txt`, concurrent process stages B on `a.txt`.
        let repo = init_repo();
        fs::write(repo.path().join("a.txt"), "version-A\n").expect("write A");
        let repo_root = repo.path().to_path_buf();
        let stage_b = move || {
            fs::write(repo_root.join("a.txt"), "version-B\n").expect("write B");
            let out = test_git_cmd(&repo_root)
                .args(["add", "a.txt"])
                .output()
                .expect("concurrent add B");
            assert!(out.status.success());
        };
        let overrides = SourceOverrides {
            before_install: Some(&stage_b),
            ..hermetic_sources()
        };
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["a.txt".to_string()],
                dry_run: false,
            },
            overrides,
        )
        .expect_err("concurrent same-path update must refuse");
        assert!(err.contains("changed concurrently"), "{err}");
        assert_eq!(
            staged_blob_bytes(repo.path(), "a.txt"),
            b"version-B\n",
            "concurrently staged version B must stay intact"
        );
        assert!(
            !repo.path().join(".git").join("index.lock").exists(),
            "index.lock must be cleaned up on conflict"
        );
        assert!(
            !has_private_index_leftovers(repo.path()),
            "temporary index files must be cleaned up on conflict"
        );

        // Case 2: AeroFTP prepares a removal of `del.txt`, concurrent process
        // stages a new version B of `del.txt` before install.
        let repo_del = init_repo();
        fs::write(repo_del.path().join("del.txt"), "original\n").expect("write del");
        run(repo_del.path(), &["add", "del.txt"]);
        run(repo_del.path(), &["commit", "-qm", "add del.txt"]);
        fs::remove_file(repo_del.path().join("del.txt")).expect("delete del.txt");
        let repo_del_root = repo_del.path().to_path_buf();
        let stage_del_b = move || {
            fs::write(repo_del_root.join("del.txt"), "revived-B\n").expect("write revived B");
            let out = test_git_cmd(&repo_del_root)
                .args(["add", "del.txt"])
                .output()
                .expect("concurrent add revived B");
            assert!(out.status.success());
        };
        let del_overrides = SourceOverrides {
            before_install: Some(&stage_del_b),
            ..hermetic_sources()
        };
        let del_err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo_del.path().to_string_lossy().into_owned(),
                paths: vec!["del.txt".to_string()],
                dry_run: false,
            },
            del_overrides,
        )
        .expect_err("concurrent same-path update during removal must refuse");
        assert!(del_err.contains("changed concurrently"), "{del_err}");
        assert_eq!(
            staged_blob_bytes(repo_del.path(), "del.txt"),
            b"revived-B\n",
            "revived version B must not be deleted"
        );
        assert!(!repo_del.path().join(".git").join("index.lock").exists());
        assert!(!has_private_index_leftovers(repo_del.path()));
    }

    /// P2: Staging an empty file previously marked with `git add -N`
    /// (intent-to-add) must promote it into a real stage-0 index entry so
    /// `git write-tree` includes it, leave an unselected intent-to-add sibling
    /// untouched as intent-to-add, and still run the filter post-check on
    /// promoted intent-to-add entries.
    #[test]
    fn git_stage_promotes_empty_intent_to_add_file_and_keeps_unselected_ita() {
        let repo = init_repo();
        run(repo.path(), &["config", "filter.x.clean", "tr a-z A-Z"]);
        fs::write(repo.path().join(".gitattributes"), "*.bin filter=x\n").expect("write attrs");
        run(repo.path(), &["add", ".gitattributes"]);
        run(repo.path(), &["commit", "-qm", "attrs"]);

        fs::write(repo.path().join("empty.txt"), b"").expect("write empty");
        fs::write(repo.path().join("other_ita.txt"), b"").expect("write other_ita");
        fs::write(repo.path().join("filtered.bin"), b"").expect("write filtered.bin");
        run(
            repo.path(),
            &["add", "-N", "empty.txt", "other_ita.txt", "filtered.bin"],
        );

        let write_tree_names = |repo_path: &Path| -> Vec<String> {
            let tree_out = test_git_cmd(repo_path)
                .args(["write-tree"])
                .output()
                .expect("write-tree");
            assert!(tree_out.status.success());
            let tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
            let ls_out = test_git_cmd(repo_path)
                .args(["ls-tree", "--name-only", &tree])
                .output()
                .expect("ls-tree");
            assert!(ls_out.status.success());
            String::from_utf8_lossy(&ls_out.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        };

        // Sanity: before staging, none of the intent-to-add files appear in write-tree.
        let before_tree = write_tree_names(repo.path());
        assert!(!before_tree.iter().any(|n| n == "empty.txt"));
        assert!(!before_tree.iter().any(|n| n == "other_ita.txt"));

        git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["empty.txt".to_string()],
                dry_run: false,
            },
            hermetic_sources(),
        )
        .expect("staging empty intent-to-add file must succeed");

        let after_tree = write_tree_names(repo.path());
        assert!(
            after_tree.iter().any(|n| n == "empty.txt"),
            "empty.txt must be promoted into write-tree: {after_tree:?}"
        );
        assert!(
            !after_tree.iter().any(|n| n == "other_ita.txt"),
            "unselected other_ita.txt must remain intent-to-add: {after_tree:?}"
        );
        let entries = read_index_entries(repo.path(), None).expect("read entries");
        assert!(
            !entries[b"empty.txt".as_slice()][0].intent_to_add,
            "empty.txt must no longer be marked intent_to_add"
        );
        assert!(
            entries[b"other_ita.txt".as_slice()][0].intent_to_add,
            "other_ita.txt must still be marked intent_to_add"
        );

        // Filtered empty intent-to-add file must be refused and stay intent-to-add.
        let err = git_stage_with_sources(
            CodingGitStageRequest {
                workspace_root: repo.path().to_string_lossy().into_owned(),
                paths: vec!["filtered.bin".to_string()],
                dry_run: false,
            },
            hermetic_sources(),
        )
        .expect_err("filtered intent-to-add file must refuse");
        assert!(err.contains("filtered.bin (filter=x)"), "{err}");
        let entries_after = read_index_entries(repo.path(), None).expect("read entries");
        assert!(
            entries_after[b"filtered.bin".as_slice()][0].intent_to_add,
            "refused filtered.bin must remain intent_to_add"
        );
        assert!(!write_tree_names(repo.path())
            .iter()
            .any(|n| n == "filtered.bin"));
    }

    /// P3: Empty trailing sources (including a BOM-only file stripped to empty
    /// by `read_attributes_source`) must not append a `\r\n` separator that
    /// would push a 104,857,598-byte or 104,857,599-byte first source to
    /// Git's 100 MiB size limit.
    #[test]
    fn attributes_snapshot_bytes_skips_empty_sources_at_size_limit() {
        let dir = tempfile::tempdir().expect("dir");
        let bom_only = dir.path().join("bom-only.gitattributes");
        fs::write(&bom_only, UTF8_BOM).expect("write bom-only");
        let stripped_bom = read_attributes_source(&bom_only)
            .expect("read bom-only")
            .expect("file exists");
        assert!(stripped_bom.is_empty());

        for size in [
            GIT_ATTR_MAX_FILE_SIZE as usize - 2,
            GIT_ATTR_MAX_FILE_SIZE as usize - 1,
        ] {
            let first = vec![b'#'; size];
            let snapshot = attributes_snapshot_bytes(vec![first.clone(), stripped_bom.clone()])
                .expect("empty second source must not trigger size limit");
            assert_eq!(snapshot.len(), size);
            assert_eq!(snapshot, first);
        }
    }
}
