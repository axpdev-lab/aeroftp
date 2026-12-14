// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Git-specialized coding-agent operations.

use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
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
const DANGEROUS_CONFIG_KEY_REGEX: &str = r"^(filter|diff|gpg)\..*\.(clean|smudge|process|required|textconv|command|cachetextconv|program|defaultkeycommand)$|^pager\.|^credential(\..*)?\.helper$|^protocol\..*\.allow$|^remote\..*\.(uploadpack|receivepack|vcs|proxy)$|^alias\.";

/// Matches repository-local/included config keys that could execute arbitrary
/// commands, hijack TLS/proxy transport, invoke remote helpers/submodules, or
/// load conditional includes during a user-initiated `git push` where global
/// user SSH/credential config is preserved.
const UNSAFE_REPO_PUSH_CONFIG_REGEX: &str = r"^core\.(sshcommand|gitproxy|askpass|hookspath|pager|editor)$|^credential(\..*)?\.helper$|^remote\..*\.(receivepack|uploadpack|proxy|proxyauthmethod|vcs)$|^protocol(\..*)?\.allow$|^http(\..*)?\.(proxy|proxyauthmethod|sslverify|sslcainfo|sslcapath|sslcert|sslkey|sslkeytype|sslbackend|extraheader|cookiefile|savecookies|followredirects)$|^https\.|^gpg\.|^push\.(gpgsign|recursesubmodules)$|^submodule\.recurse$|^filter\..*\.(clean|smudge|process)$|^pager\.|^alias\.|^url\.|^include\.path$|^includeif\..*\.path$";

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
    let workspace = validate_git_workspace(&workspace_root)?;
    let pathspecs = normalize_optional_paths(&workspace.workspace_root, paths)?;
    git_status_for_workspace(&workspace, &pathspecs)
}

pub fn git_diff(req: CodingGitDiffRequest) -> Result<CodingGitDiffResult, String> {
    let workspace = validate_git_workspace(&req.workspace_root)?;
    let pathspecs = normalize_optional_paths(&workspace.workspace_root, req.paths)?;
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
    let numstat = run_git_stdout(&workspace.workspace_root, &numstat_args)?;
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
    let diff_full = run_git_stdout(&workspace.workspace_root, &diff_args)?;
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
    let workspace = validate_git_workspace(&req.workspace_root)?;
    let paths = normalize_required_paths(&workspace.workspace_root, req.paths)?;
    reject_disabled_filters_for_stage(&workspace.workspace_root, &paths)?;
    let before = git_status_for_workspace(&workspace, &paths)?;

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

    let mut add_args = literal_git_args(["add"]);
    append_pathspecs(&mut add_args, &paths);
    run_git_stdout(&workspace.workspace_root, &add_args)?;
    let after = git_status_for_workspace(&workspace, &paths)?;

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
    let workspace = validate_git_workspace(&req.workspace_root)?;
    let message = validate_commit_message(&req.message)?;
    let before = git_status_for_workspace(&workspace, &[])?;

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
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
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
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let commit_hash = run_git_stdout(
        &workspace.workspace_root,
        &str_git_args(["rev-parse", "HEAD"]),
    )
    .ok()
    .map(|hash| hash.trim().to_string())
    .filter(|hash| !hash.is_empty());
    let after = git_status_for_workspace(&workspace, &[])?;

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
    let status = run_git_stdout(&workspace.workspace_root, &args)?;
    let head = run_git_stdout(
        &workspace.workspace_root,
        &str_git_args(["rev-parse", "--short", "HEAD"]),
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
            stderr.trim()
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
    build_isolated_git_command_with_extra_config(root, args, extra_env, &[])
}

fn build_isolated_git_command_with_extra_config(
    root: &Path,
    args: &[OsString],
    extra_env: &[(&str, &str)],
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
    if let Some(ty) = value_type {
        cmd.args(["--type", ty]);
    }
    cmd.args(["--null", "--get", key]);
    parse_config_get_output(cmd.output().map_err(map_git_spawn_error)?, key)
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
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!(
                "Failed to read git config '{key}' ({}): {}",
                exit_code(&output.status),
                stderr.trim()
            ))
        }
    }
}

fn run_isolated_git_output_with_env(
    root: &Path,
    args: &[OsString],
    extra_env: &[(&str, &str)],
) -> Result<std::process::Output, String> {
    let mut cmd = build_isolated_git_command(root, args, extra_env)?;
    cmd.output().map_err(map_git_spawn_error)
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
    let mut cmd = build_isolated_git_command_with_extra_config(root, args, &[], extra_config)?;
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
                stderr.trim()
            ));
        }
    }

    let mut overrides: BTreeMap<String, String> = BTreeMap::new();
    for raw_key in output.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let key = std::str::from_utf8(raw_key).map_err(|_| {
            "Refusing git repository with non-UTF-8 executable config key".to_string()
        })?;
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

/// Refuse `coding_git_stage` (both real and dry-run) if any concrete file
/// selected by `paths` (including directory expansion, respecting `.gitignore`)
/// carries an active git `filter` attribute (such as `filter=lfs`), including
/// rules declared via the effective `core.attributesFile` or a driver
/// literally named `unset`. Staging with filters disabled would silently write
/// raw uncleaned bytes into the index instead of the expected filter output.
fn reject_disabled_filters_for_stage(
    workspace_root: &Path,
    paths: &[String],
) -> Result<(), String> {
    reject_disabled_filters_for_stage_with_config(workspace_root, paths, None, None)
}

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

fn reject_disabled_filters_for_stage_with_config(
    workspace_root: &Path,
    paths: &[String],
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<(), String> {
    let mut ls_args = literal_git_args([
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
    ]);
    append_pathspecs(&mut ls_args, paths);
    let ls_out = run_isolated_git_output(workspace_root, &ls_args)?;
    if !ls_out.status.success() {
        let stderr = String::from_utf8_lossy(&ls_out.stderr);
        return Err(format!(
            "Refusing coding_git_stage: failed to expand paths for filter check ({}): {}",
            exit_code(&ls_out.status),
            stderr.trim()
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

    let mut stdin_buf = Vec::new();
    for entry in &candidates {
        stdin_buf.extend_from_slice(entry);
        stdin_buf.push(0);
    }

    // `git check-attr` is purely metadata-only and never executes filters, hooks,
    // fsmonitor, or transports. Pass the attributes file Git itself would read
    // (`core.attributesFile` in Git's scope order, so a repository setting wins
    // over the global one and an empty value turns the file off; preserving
    // spaces and resolving relative paths against the repo root) so filters it
    // selects are still detected and refused before `git add` touches the index.
    let attr_file = resolve_effective_attributes_file(
        workspace_root,
        global_config_override,
        system_config_override,
    )?;
    let mut extra_cfg: Vec<(&str, OsString)> = Vec::new();
    if let Some(ref attr_path) = attr_file {
        extra_cfg.push(("core.attributesFile", attr_path.as_os_str().to_os_string()));
    }

    let attr_out = run_isolated_git_output_with_stdin_and_extra_config(
        workspace_root,
        &str_git_args(["check-attr", "--stdin", "-z", "filter"]),
        &stdin_buf,
        &extra_cfg,
    )?;
    if !attr_out.status.success() {
        let stderr = String::from_utf8_lossy(&attr_out.stderr);
        return Err(format!(
            "Refusing coding_git_stage: failed to inspect gitattributes filters ({}): {}",
            exit_code(&attr_out.status),
            stderr.trim()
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

fn reject_outgoing_lfs_push_for_commit_with_options(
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
            let branch_out = run_isolated_git_output(
                root,
                &str_git_args(["symbolic-ref", "--quiet", "--short", "HEAD"]),
            )?;
            if branch_out.status.success() {
                let name = String::from_utf8_lossy(&branch_out.stdout)
                    .trim()
                    .to_string();
                if name.is_empty() {
                    None
                } else {
                    Some(name)
                }
            } else {
                None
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
                            stderr.trim()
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
            stderr.trim()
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

    // 2. Check small outgoing blobs (<= 1024 bytes) for Git LFS pointer headers.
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
            stderr.trim()
        ));
    }

    let mut small_blobs = String::new();
    let metadata = std::str::from_utf8(&check_out.stdout).map_err(|_| INVALID_BLOB_BATCH)?;
    let mut lines = metadata.lines();
    for oid in &outgoing_oids {
        let header = lines.next().ok_or(INVALID_BLOB_BATCH)?;
        if checked_blob_size(header, oid)? <= 1024 {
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
            stderr.trim()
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

const SENTINEL_UNSET_FILTER: &str = "__aero_sentinel_unset__";
const SENTINEL_UNSPECIFIED_FILTER: &str = "__aero_sentinel_unspecified__";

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

fn init_scratch_attr_repo(
    source_repo: &Path,
) -> Result<(tempfile::TempDir, Option<String>), String> {
    let scratch = tempfile::tempdir()
        .map_err(|e| format!("Failed to create temporary git attributes workspace: {e}"))?;
    let mut init_cmd = crate::hidden_command("git");
    init_cmd.current_dir(scratch.path());
    for var in STRIPPED_GIT_ENV_VARS {
        init_cmd.env_remove(var);
    }
    init_cmd
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .args(["init", "-q", "--template="]);
    let init_out = init_cmd.output().map_err(map_git_spawn_error)?;
    if !init_out.status.success() {
        let stderr = String::from_utf8_lossy(&init_out.stderr);
        return Err(format!(
            "Failed to initialize isolated git attributes workspace ({}): {}",
            exit_code(&init_out.status),
            stderr.trim()
        ));
    }
    let ignore_case = read_git_config_value(source_repo, "core.ignoreCase", false, None);
    Ok((scratch, ignore_case))
}

fn write_scratch_rel_file(
    scratch_root: &Path,
    rel_bytes: &[u8],
    content: &[u8],
) -> Result<(), String> {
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
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to prepare isolated .gitattributes dir: {e}"))?;
    }
    std::fs::write(&dest, content)
        .map_err(|e| format!("Failed to write isolated .gitattributes file: {e}"))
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
    let mut cmd = crate::hidden_command("git");
    cmd.current_dir(scratch_root);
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
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .arg("--no-pager")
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
    cmd.args(["check-attr", "--stdin", "-z", "filter"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(map_git_spawn_error)?;
    let stdin = child.stdin.take();
    std::thread::scope(|s| {
        let writer = stdin.map(|mut pipe| s.spawn(move || pipe.write_all(stdin_paths)));
        let out = child.wait_with_output().map_err(map_git_spawn_error)?;
        if let Some(handle) = writer {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e))
                    if e.kind() == std::io::ErrorKind::BrokenPipe && !out.status.success() => {}
                Ok(Err(e)) => return Err(format!("Failed to write to git check-attr stdin: {e}")),
                Err(_) => return Err("Git check-attr stdin writer thread panicked".to_string()),
            }
        }
        Ok(out)
    })
}

/// Paths per `ls-tree` call when listing candidate attribute files, so a push
/// touching many directories never reaches the platform's argument limit.
const ATTR_CANDIDATES_PER_CALL: usize = 256;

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
    for chunk in candidates.chunks(ATTR_CANDIDATES_PER_CALL) {
        let mut args: Vec<OsString> = vec![
            OsString::from("--literal-pathspecs"),
            OsString::from("ls-tree"),
            OsString::from("--full-tree"),
            OsString::from("-z"),
            OsString::from(commit_oid),
            OsString::from("--"),
        ];
        for candidate in chunk {
            args.push(os_bytes_to_pathbuf(candidate)?.into_os_string());
        }
        let tree_out = run_isolated_git_output(root, &args)?;
        if !tree_out.status.success() {
            let stderr = String::from_utf8_lossy(&tree_out.stderr);
            return Err(format!(
                "Refusing git push: failed to inspect committed tree for Git LFS ({}): {}",
                exit_code(&tree_out.status),
                stderr.trim()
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
            stderr.trim()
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
            stderr.trim()
        ));
    }

    Ok(checked_filter_values(&attr_out.stdout, paths)?
        .iter()
        .any(|(_, value)| *value == b"lfs"))
}

/// Rewrite literal `filter=unset` and `filter=unspecified` tokens in an
/// attributes file into unambiguous sentinel driver names while leaving
/// `-filter`, `!filter`, patterns, quotes, and macro definitions intact so
/// native `git check-attr` can distinguish driver selection from exemptions.
fn rewrite_ambiguous_filter_tokens(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 64);
    for line in raw.split_inclusive(|&b| b == b'\n') {
        let (body, line_end) = if let Some(stripped) = line.strip_suffix(b"\r\n") {
            (stripped, &b"\r\n"[..])
        } else if let Some(stripped) = line.strip_suffix(b"\n") {
            (stripped, &b"\n"[..])
        } else {
            (line, &b""[..])
        };

        let first_non_ws = body
            .iter()
            .position(|&b| !b.is_ascii_whitespace())
            .unwrap_or(body.len());
        if first_non_ws >= body.len() || body[first_non_ws] == b'#' {
            out.extend_from_slice(line);
            continue;
        }

        // Advance past the pattern (handling C-quoted `"..."` and `\ ` escapes).
        let mut i = first_non_ws;
        if body[i] == b'"' {
            i += 1;
            while i < body.len() {
                if body[i] == b'\\' && i + 1 < body.len() {
                    i += 2;
                } else if body[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
        } else {
            while i < body.len() {
                if body[i] == b'\\' && i + 1 < body.len() {
                    i += 2;
                } else if body[i].is_ascii_whitespace() {
                    break;
                } else {
                    i += 1;
                }
            }
        }

        out.extend_from_slice(&body[..i]);
        let mut rest = &body[i..];
        while !rest.is_empty() {
            if rest[0].is_ascii_whitespace() {
                let ws_end = rest
                    .iter()
                    .position(|&b| !b.is_ascii_whitespace())
                    .unwrap_or(rest.len());
                out.extend_from_slice(&rest[..ws_end]);
                rest = &rest[ws_end..];
            } else {
                let tok_end = rest
                    .iter()
                    .position(|&b| b.is_ascii_whitespace())
                    .unwrap_or(rest.len());
                let tok = &rest[..tok_end];
                if tok == b"filter=unset" {
                    out.extend_from_slice(b"filter=");
                    out.extend_from_slice(SENTINEL_UNSET_FILTER.as_bytes());
                } else if tok == b"filter=unspecified" {
                    out.extend_from_slice(b"filter=");
                    out.extend_from_slice(SENTINEL_UNSPECIFIED_FILTER.as_bytes());
                } else {
                    out.extend_from_slice(tok);
                }
                rest = &rest[tok_end..];
            }
        }
        out.extend_from_slice(line_end);
    }
    out
}

/// Disambiguate `filter=unset` vs `-filter` and `filter=unspecified` vs
/// `!filter`/unspecified using native `git check-attr` in an isolated scratch
/// repository. Faithfully honors Git's symlink non-traversal, index fallback
/// when a tracked `.gitattributes` is absent/symlinked, untracked ignored
/// `.gitattributes`, common-dir `info/attributes` (for linked worktrees), and
/// `core.ignoreCase`. Fails closed on any unreadable or indeterminate source.
fn disambiguate_ambiguous_filter_attrs_native(
    workspace_root: &Path,
    ambiguous_paths: &[(&[u8], &[u8])],
    global_attr_file: Option<&Path>,
) -> Result<Vec<String>, String> {
    let (scratch, ignore_case) = init_scratch_attr_repo(workspace_root)?;

    // 1. Global attributes file (if configured and present).
    let scratch_global_attr = if let Some(global_path) = global_attr_file {
        let meta = std::fs::symlink_metadata(global_path).map_err(|e| {
            format!("Refusing coding_git_stage: cannot inspect global attributes file: {e}")
        })?;
        if meta.file_type().is_file() {
            let content = std::fs::read(global_path).map_err(|e| {
                format!("Refusing coding_git_stage: cannot read global attributes file: {e}")
            })?;
            let rewritten = rewrite_ambiguous_filter_tokens(&content);
            let dst = scratch.path().join(".git").join("aero-global-attributes");
            std::fs::write(&dst, rewritten).map_err(|e| {
                format!(
                    "Refusing coding_git_stage: failed to stage isolated global attributes: {e}"
                )
            })?;
            Some(dst)
        } else {
            return Err(
                "Refusing coding_git_stage: ambiguous non-regular global attributes file".into(),
            );
        }
    } else {
        None
    };

    // 2. Repository `.gitattributes` files (working tree + index, WITHOUT
    // `--exclude-standard` so ignored working-tree `.gitattributes` are seen).
    let ls_out = run_isolated_git_output(
        workspace_root,
        &literal_git_args(["ls-files", "--cached", "--others", "-z"]),
    )?;
    if !ls_out.status.success() {
        let stderr = String::from_utf8_lossy(&ls_out.stderr);
        return Err(format!(
            "Refusing coding_git_stage: failed to enumerate .gitattributes for filter disambiguation ({}): {}",
            exit_code(&ls_out.status),
            stderr.trim()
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
        let content = match std::fs::symlink_metadata(&wt_path) {
            Ok(meta) if meta.file_type().is_file() => std::fs::read(&wt_path).map_err(|e| {
                format!("Refusing coding_git_stage: cannot read .gitattributes: {e}")
            })?,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "Refusing coding_git_stage: cannot inspect .gitattributes: {e}"
                ));
            }
            Ok(_) | Err(_) => {
                // Git does not follow symlinks for `.gitattributes` and falls back
                // to the index blob `:path` when the working-tree file is missing
                // or is a symlink.
                let mut spec = OsString::from(":");
                spec.push(os_bytes_to_pathbuf(rel_bytes)?.as_os_str());
                let cat_out = run_isolated_git_output(
                    workspace_root,
                    &[OsString::from("cat-file"), OsString::from("blob"), spec],
                )?;
                if !cat_out.status.success() {
                    return Err("Refusing coding_git_stage: cannot verify index attributes".into());
                }
                cat_out.stdout
            }
        };
        let rewritten = rewrite_ambiguous_filter_tokens(&content);
        write_scratch_rel_file(scratch.path(), rel_bytes, &rewritten)?;
    }

    // 3. Common-dir `info/attributes` (supports normal repos and linked worktrees).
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
            let content = std::fs::read(&info_attr_path).map_err(|e| {
                format!("Refusing coding_git_stage: cannot read info/attributes: {e}")
            })?;
            let rewritten = rewrite_ambiguous_filter_tokens(&content);
            let dst_info_dir = scratch.path().join(".git").join("info");
            std::fs::create_dir_all(&dst_info_dir).map_err(|e| {
                format!("Refusing coding_git_stage: failed to prepare scratch info dir: {e}")
            })?;
            std::fs::write(dst_info_dir.join("attributes"), rewritten).map_err(|e| {
                format!("Refusing coding_git_stage: failed to write scratch info/attributes: {e}")
            })?;
        }
        Ok(_) => return Err("Refusing coding_git_stage: non-regular info/attributes".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "Refusing coding_git_stage: cannot inspect info/attributes: {e}"
            ));
        }
    }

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
            stderr.trim()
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

/// The attributes file Git reads besides the repository's own: the effective
/// `core.attributesFile` (system, global and repository scopes in Git's order,
/// so a repository setting overrides the global one), turned off by an empty
/// value, or the XDG default when no scope sets it.
fn resolve_effective_attributes_file(
    root: &Path,
    global_config_override: Option<&Path>,
    system_config_override: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    match read_effective_git_config_entry(
        root,
        "core.attributesFile",
        Some("path"),
        global_config_override,
        system_config_override,
    )? {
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
    if global_config_override.is_some() || system_config_override.is_some() {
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

fn is_git_lfs_pointer_bytes(content: &[u8]) -> bool {
    let has_version = GIT_LFS_POINTER_VERSIONS.iter().any(|version| {
        content
            .strip_prefix(b"version ".as_slice())
            .and_then(|rest| rest.strip_prefix(*version))
            .is_some_and(|rest| rest.starts_with(b"\n") || rest.starts_with(b"\r\n"))
    });
    if !has_version {
        return false;
    }
    content.windows(12).any(|w| w == b"\noid sha256:")
        || content.windows(13).any(|w| w == b"\r\noid sha256:")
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
                stderr.trim()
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
mod tests {
    use super::*;
    use std::fs;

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

    fn test_git_cmd(repo: &Path) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for var in STRIPPED_GIT_ENV_VARS {
            cmd.env_remove(var);
        }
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
            ("gpg.program", "/tmp/evil-gpg"),
            ("include.path", "/tmp/extra.gitconfig"),
            (
                "includeIf.hasconfig:remote.*.url:https://github.com/**.path",
                "/tmp/extra.gitconfig",
            ),
        ] {
            let repo = init_repo();
            run(repo.path(), &["config", key, value]);
            let err = reject_unsafe_repo_push_config(repo.path())
                .expect_err(&format!("{key} must be refused"));
            assert!(err.contains("unsafe override"), "{key}: {err}");
        }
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

            // Legacy LFS pointer, no .gitattributes: must be refused.
            let eol = if header.ends_with("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let legacy_pointer = format!(
                "{header}oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393{eol}size 12345{eol}"
            );
            fs::write(repo.path().join("legacy.dat"), legacy_pointer)
                .expect("write legacy pointer");
            run(repo.path(), &["add", "legacy.dat"]);
            run(repo.path(), &["commit", "-qm", "add legacy lfs pointer"]);

            let err = reject_outgoing_lfs_push(repo.path(), "origin", None)
                .expect_err("legacy LFS pointer header must be refused");
            assert!(err.contains("Git LFS"), "{header}: {err}");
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
            resolve_effective_attributes_file(cleared.path(), Some(&global_cfg), None)
                .expect("resolve"),
            None
        );
        assert_eq!(
            resolve_effective_attributes_file(repo.path(), Some(&global_cfg), None)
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
    fn git_stage_refuses_ambiguous_symlinked_global_attributes() {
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
        assert!(err.contains("non-regular global"), "{err}");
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
        let key = format!("credential.https://user:{secret_token}@github.com.helper");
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
            sanitize_git_error_urls(
                "fatal: unable to access 'https://user:TOPSECRET@github.com/a/b.git/'"
            ),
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
}
