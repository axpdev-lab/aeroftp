//! Local-filesystem tool handlers condivisi GUI + CLI (T3 Gate 2 Area A).
//!
//! Ogni funzione `pub async fn local_xxx(ctx, args) -> Result<Value, ToolError>`
//! è l'unica implementazione canonica del tool: i dispatcher legacy
//! (`execute_ai_tool` in ai_tools.rs, `execute_cli_tool` in bin/aeroftp_cli.rs)
//! delegano qui via `ai_core::tools::dispatch_tool`.
//!
//! Semantica scelta (vedi handoff doc):
//! - path resolution via `ctx.context_local_path()`: CLI torna `None` e il
//!   comportamento resta equivalente al `resolve_path` pre-T3.
//! - async con `spawn_blocking` per disk_usage/find_duplicates/grep (erano
//!   sync nel CLI; la conversione è una win di non-bloccante).
//! - output shape GUI = canonica. CLI cambia forma ma in senso additivo
//!   (campi extra, non rimossi). Vedi CHANGELOG per il riepilogo.
//! - progress events via `ctx.event_sink().emit_tool_progress()`: CLI
//!   li scrive su stderr, GUI li emette via Tauri.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use serde_json::{json, Value};

use crate::ai_core::event_sink::ToolProgress;
use crate::ai_core::tools::{ToolCtx, ToolError};
use crate::dedupe::SimilarityMode;

// ─── Helpers (portati da ai_tools.rs, self-contained) ────────────────────

/// Risoluzione relativa. `base` = `ctx.context_local_path()`.
/// - path assoluto: ritornato invariato (no concatenazione col base).
/// - `~` o `~/...`: espanso a `$HOME` / `%USERPROFILE%` quando disponibile.
///   Indispensabile per il fallback `remote-unmounted` in App.tsx che inietta
///   `~` come local panel path, e per i modelli che emettono shell-style
///   abbreviations.
/// - path relativo + base presente: join con il base.
/// - path relativo + base assente: ritornato invariato (cwd del processo).
pub(crate) fn resolve_local_path(path: &str, base: Option<&str>) -> String {
    let p = std::path::Path::new(path);
    // A POSIX-rooted path ("/home/...") is absolute for this tool on every OS. On Windows
    // `Path::is_absolute()` is false for a leading-slash path (it expects `C:\...` or a UNC
    // prefix), which would otherwise re-base an already-rooted path against `base`. Treat a
    // leading `/` as absolute too so a model-emitted rooted path resolves identically on
    // Windows and Unix.
    if p.is_absolute() || path.starts_with('/') {
        return path.to_string();
    }
    // Tilde expansion: applies whether or not a base is provided.
    if path == "~" {
        if let Some(home) = home_dir_string() {
            return home;
        }
    } else if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = home_dir_string() {
            return format!("{}/{}", home.trim_end_matches('/'), rest);
        }
    }
    if let Some(base_dir) = base {
        if !base_dir.is_empty() {
            return format!("{}/{}", base_dir.trim_end_matches('/'), path);
        }
    }
    path.to_string()
}

fn home_dir_string() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok())
        .filter(|s| !s.is_empty())
}

/// Component-aware prefix check. `/bootcamp` non matcha `/boot`,
/// `/boot/efi` sì. Risolve M-1 finding del Gate 2 audit.
pub(crate) fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    path_below(path, prefix).is_some()
}

/// What follows `prefix` in `path`, component-aware: `Some("")` for the
/// prefix itself. A prefix that already ends in a separator (the root `/`) is
/// not given a second one, so everything absolute lies below `/`: with `//`
/// the root held nothing, and an extraction into `/` passed the guard.
fn path_below<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if path == prefix {
        return Some("");
    }
    let rest = path.strip_prefix(prefix)?;
    if prefix.ends_with('/') {
        Some(rest)
    } else {
        rest.strip_prefix('/')
    }
}

/// System locations no AI tool reads or writes.
const SYSTEM_DENIED: [&str; 9] = [
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/root",
    "/etc/shadow",
    "/etc/passwd",
    "/etc/ssh",
    "/etc/sudoers",
];

/// Locations under the user's home no AI tool reads or writes.
const HOME_DENIED: [&str; 8] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".config/gcloud",
    ".docker",
    ".config/aeroftp",
    ".vault-token",
];

/// `home` as given (trailing separators dropped) and as resolved, in native
/// spelling: on Unix a backslash in the home's name stays a filename byte, so
/// the protected entries built from it match the native candidates.
fn native_home_spellings(home: Option<&str>) -> Vec<String> {
    let Some(home) = home.filter(|h| !h.is_empty()) else {
        return Vec::new();
    };
    let mut given = home.to_string();
    while given.len() > 1 && (given.ends_with('/') || (cfg!(windows) && given.ends_with('\\'))) {
        given.pop();
    }
    let mut homes = vec![given];
    if let Ok(real) = std::fs::canonicalize(home) {
        let real = real.to_string_lossy().into_owned();
        if !homes.contains(&real) {
            homes.push(real);
        }
    }
    homes
}

/// The canonical, comparable form of `path`, following symlinks and with a
/// tail that does not exist yet re-appended (see `resolve_existing_prefix`).
fn canonical_comparable(path: &str) -> Option<String> {
    resolve_existing_prefix(std::path::Path::new(path))
        .map(|real| comparable_path(&real.to_string_lossy(), cfg!(windows)))
}

/// The canonical, native-comparable form of `path`: on Windows identical to
/// `canonical_comparable`; on Unix backslashes stay literal filename bytes so
/// containment, existence, and relative remainders agree on the exact path.
fn canonical_native(path: &str) -> Option<String> {
    resolve_existing_prefix(std::path::Path::new(path)).map(|real| native_comparable_path(&real))
}

/// Whether `path` is one no recursive delete, trash, move or rename may take:
/// the filesystem root, the user's home or one of its ancestors, compared on
/// the real path. A spelling check let `$HOME/.` through (deep scan item 23).
pub(crate) fn is_dangerous_root(path: &str) -> bool {
    is_dangerous_root_for(home_dir_string().as_deref(), path)
}

fn is_dangerous_root_for(home: Option<&str>, path: &str) -> bool {
    let Some(real_comparable) = canonical_comparable(path) else {
        return true;
    };
    if is_filesystem_root(&real_comparable) {
        return true;
    }
    let Some(real_native) = canonical_native(path) else {
        return true;
    };
    native_home_spellings(home)
        .iter()
        .map(|h| native_comparable_path(std::path::Path::new(h)))
        .any(|h| path_matches_prefix(&h, &real_native))
}

/// Whether a path in `comparable_path` form is the root of a filesystem: `/`,
/// a Windows drive root (`\\?\E:\` compares as `e:`, since the trailing
/// slash is dropped) or a UNC share root (`//server/share`). A drive other
/// than the home's is no ancestor of the home, so only this test refuses it.
fn is_filesystem_root(comparable: &str) -> bool {
    if comparable.is_empty() || comparable == "/" {
        return true;
    }
    let bytes = comparable.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    if let Some(unc) = comparable.strip_prefix("//") {
        return unc.split('/').filter(|part| !part.is_empty()).count() <= 2;
    }
    false
}

/// The first protected location (system or home) that exists inside `root`:
/// what a recursive delete, trash, move or rename of `root` would take with
/// it, though `root` itself passes the policy (deep scan item 22: deleting
/// `~/.config` took `~/.config/aeroftp`).
pub(crate) fn protected_location_within(root: &str) -> Option<String> {
    protected_location_below(root, true)
}

/// The first protected location (system or home) below `root`, whether it
/// exists yet or not: where a write into `root` could create one. An
/// extraction creates the folders its entries name, so a fresh home without
/// `~/.ssh` would otherwise take `.ssh/authorized_keys` (deep scan item 42).
pub(crate) fn protected_location_creatable_within(root: &str) -> Option<String> {
    protected_location_below(root, false)
}

fn protected_location_below(root: &str, existing_only: bool) -> Option<String> {
    protected_location_below_in(&PathPolicy::current(), root, existing_only)
}

/// `protected_location_below` against `policy`. Both containment and
/// existence use the native spelling so on Unix a backslash in a folder name
/// stays literal instead of colliding with an unrelated slash-separated path.
fn protected_location_below_in(
    policy: &PathPolicy,
    root: &str,
    existing_only: bool,
) -> Option<String> {
    let real = canonical_native(root)?;
    policy
        .protected
        .iter()
        .find(|protected| {
            protected.native != real
                && path_matches_prefix(&protected.native, &real)
                && (!existing_only || may_exist(std::path::Path::new(&protected.native)))
        })
        .map(|protected| protected.native.clone())
}

/// Whether `path` exists, or could not be inspected: a folder that refuses
/// traversal can still be renamed, so an inspection error counts as present
/// (fail closed). Only a clear absence is absent.
fn may_exist(path: &std::path::Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// The protected location a move or rename of `source` to `dest` would
/// create: one below `dest` whose counterpart below `source` exists. The
/// destination passing the policy says nothing of the children it carries
/// (`staging/.config/aeroftp` moved into a home without `~/.config`).
fn carried_into_protected(source: &str, dest: &str) -> Option<String> {
    carried_into_protected_in(&PathPolicy::current(), source, dest)
}

fn carried_into_protected_in(policy: &PathPolicy, source: &str, dest: &str) -> Option<String> {
    let dest_real = canonical_native(dest)?;
    policy
        .protected
        .iter()
        .find(|protected| {
            path_below(&protected.native, &dest_real)
                .filter(|rel| !rel.is_empty())
                .is_some_and(|rel| may_exist(&std::path::Path::new(source).join(rel)))
        })
        .map(|protected| protected.native.clone())
}

/// Why a move or rename of `source` to `dest` is refused, if it is: what
/// `takes_protected` refuses at the source, or a protected location the
/// move would create below `dest`.
fn refuses_relocation(source: &str, dest: &str) -> Option<String> {
    takes_protected(source).or_else(|| {
        carried_into_protected(source, dest).map(|protected| {
            format!("{source}: moving it would create the protected path {protected}")
        })
    })
}

/// One protected location, in `comparable_path` form (for `check`) and in
/// `native_comparable_path` form (for `check_native`).
struct Protected {
    location: String,
    native: String,
    /// A system location (refused as such); otherwise one under the home.
    system: bool,
}

/// The policy's protected locations, taken once so a walk does not resolve
/// them again for every entry. Each is listed as spelled (the home ones under
/// every home spelling) and as resolved, so one reached through a symlink
/// (`~/.config -> /data/config`) is recognised at its real path as well.
pub(crate) struct PathPolicy {
    protected: Vec<Protected>,
}

impl PathPolicy {
    pub(crate) fn current() -> Self {
        Self::for_home(home_dir_string().as_deref())
    }

    /// The policy for an explicit home (`None`: no home locations), so a test
    /// builds one without touching the process-wide `HOME`.
    fn for_home(home: Option<&str>) -> Self {
        let mut protected: Vec<Protected> = Vec::new();
        let mut add = |spelled: &str, system: bool, resolve: bool| {
            let spelled_path = std::path::Path::new(spelled);
            let mut forms = vec![(
                comparable_path(spelled, cfg!(windows)),
                native_comparable_path(spelled_path),
            )];
            if resolve {
                if let Some(real) = resolve_existing_prefix(spelled_path) {
                    forms.push((
                        comparable_path(&real.to_string_lossy(), cfg!(windows)),
                        native_comparable_path(&real),
                    ));
                }
            }
            for (location, native) in forms {
                if !protected
                    .iter()
                    .any(|known| known.location == location && known.native == native)
                {
                    protected.push(Protected {
                        location,
                        native,
                        system,
                    });
                }
            }
        };
        // The system locations are Unix paths: resolved on Windows they would
        // name folders of the current drive (`C:\dev`).
        for location in SYSTEM_DENIED.iter().chain(std::iter::once(&"/run/secrets")) {
            add(location, true, cfg!(unix));
        }
        for home in native_home_spellings(home) {
            for rel in HOME_DENIED {
                add(&format!("{home}/{rel}"), false, true);
            }
        }
        PathPolicy { protected }
    }

    /// Whether the policy refuses an entry met while walking a tree, so a
    /// recursive reader skips it (and, for a folder, everything under it):
    /// the root passing the policy says nothing about what lies below (deep
    /// scan items 20, 21, 26).
    pub(crate) fn refuses(&self, entry: &std::path::Path) -> bool {
        self.check(&entry.to_string_lossy(), "path").is_err()
    }

    /// `validate_path` against this snapshot: the same refusals, without
    /// resolving the protected locations again.
    pub(crate) fn check(&self, path: &str, param: &str) -> Result<(), String> {
        if path.len() > 4096 {
            return Err(format!("{}: path exceeds 4096 characters", param));
        }
        if path.contains('\0') {
            return Err(format!("{}: path contains null bytes", param));
        }
        let normalized = path.replace('\\', "/");
        for component in normalized.split('/') {
            if component == ".." {
                return Err(format!("{}: path traversal ('..') not allowed", param));
            }
        }
        // SECVAL-A lead 7: check where a write would actually land even when
        // the tail of the path does not exist yet. Nothing resolvable: refuse.
        let Some(canonical) = resolve_existing_prefix(std::path::Path::new(path)) else {
            return Err(format!(
                "{}: cannot resolve path for the sensitive-path check: {}",
                param, path
            ));
        };
        let s = comparable_path(&canonical.to_string_lossy(), cfg!(windows));
        let normalized = comparable_path(&normalized, cfg!(windows));
        for protected in &self.protected {
            if protected.system {
                if path_matches_prefix(&s, &protected.location) {
                    return Err(format!("{}: access to system path denied: {}", param, s));
                }
            } else if path_matches_prefix(&s, &protected.location)
                || path_matches_prefix(&normalized, &protected.location)
            {
                return Err(format!("{}: access to sensitive path denied: {}", param, s));
            }
        }
        Ok(())
    }

    /// Like [`Self::check`], but validates `..` traversal using native OS path
    /// components so literal backslashes inside Unix filenames (e.g.
    /// `draft\..\notes.txt`) are preserved while real parent traversal and
    /// sensitive/system path denials remain strictly enforced.
    pub(crate) fn check_native(&self, path: &std::path::Path, param: &str) -> Result<(), String> {
        let raw = path.to_string_lossy();
        if raw.len() > 4096 {
            return Err(format!("{}: path exceeds 4096 characters", param));
        }
        if raw.contains('\0') {
            return Err(format!("{}: path contains null bytes", param));
        }
        for component in path.components() {
            if matches!(component, std::path::Component::ParentDir) {
                return Err(format!("{}: path traversal ('..') not allowed", param));
            }
        }
        let Some(canonical) = resolve_existing_prefix(path) else {
            return Err(format!(
                "{}: cannot resolve path for the sensitive-path check: {}",
                param, raw
            ));
        };
        let s = native_comparable_path(&canonical);
        let normalized = native_comparable_path(path);
        for protected in &self.protected {
            if protected.system {
                if path_matches_prefix(&s, &protected.native) {
                    return Err(format!("{}: access to system path denied: {}", param, s));
                }
            } else if path_matches_prefix(&s, &protected.native)
                || path_matches_prefix(&normalized, &protected.native)
            {
                return Err(format!("{}: access to sensitive path denied: {}", param, s));
            }
        }
        Ok(())
    }
}

/// Why a move, rename or trash of `source` is refused, if it is: a root no
/// recursive operation may take, or a folder holding a protected location.
fn takes_protected(source: &str) -> Option<String> {
    if is_dangerous_root(source) {
        return Some(format!("{source}: refusing to move away a dangerous path"));
    }
    if std::path::Path::new(source).is_dir() {
        if let Some(protected) = protected_location_within(source) {
            return Some(format!(
                "{source}: it contains the protected path {protected}"
            ));
        }
    }
    None
}

/// Path validation con deny-list sistema. Ricalca `ai_tools::validate_path`
/// usando matching component-aware (vedi `path_matches_prefix`) per evitare
/// false positive su prefissi parziali (es. `/bootcamp` vs `/boot`).
/// What a test runs at each folder a recursive copy enters.
#[cfg(test)]
pub(crate) type CopyFolderHook = Box<dyn Fn(&std::path::Path)>;

#[cfg(test)]
thread_local! {
    /// Called with each folder a recursive copy enters: a test changes the
    /// filesystem there, the way another process could while the copy runs.
    pub(crate) static COPY_FOLDER_HOOK: std::cell::RefCell<Option<CopyFolderHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn copy_folder_entered(folder: &std::path::Path) {
    COPY_FOLDER_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(folder);
        }
    });
}

pub(crate) fn validate_path(path: &str, param: &str) -> Result<(), String> {
    PathPolicy::current().check(path, param)
}

pub(crate) fn validate_path_native(path: &std::path::Path, param: &str) -> Result<(), String> {
    PathPolicy::current().check_native(path, param)
}

/// One spelling for every path the denylist compares: the Windows verbatim
/// prefix that `canonicalize` adds (`\\?\`) removed, backslashes turned into
/// slashes, no trailing slash, and lower case where the filesystem ignores
/// case. Without it a canonical Windows path (`\\?\C:\Users\me\.ssh`) never
/// matched the `/`-joined prefixes, and `.SSH` did not match `.ssh`.
pub(crate) fn comparable_path(path: &str, case_insensitive: bool) -> String {
    let path = path
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| path.strip_prefix(r"\\?\").unwrap_or(path).to_string());
    let mut out = path.replace('\\', "/");
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if case_insensitive {
        out = out.to_lowercase();
    }
    out
}

/// `comparable_path` for a native path. On Windows it is the same spelling.
/// On Unix a backslash is an ordinary filename byte, so it stays literal:
/// `.ssh\notes.txt` is a file beside `.ssh`, not one inside it, and a path Git
/// status lists must keep its meaning when it is staged. Only trailing
/// separators are dropped.
fn native_comparable_path(path: &std::path::Path) -> String {
    #[cfg(windows)]
    {
        comparable_path(&path.to_string_lossy(), true)
    }
    #[cfg(not(windows))]
    {
        let mut out = path.to_string_lossy().into_owned();
        while out.len() > 1 && out.ends_with('/') {
            out.pop();
        }
        out
    }
}

/// Canonical form of `path` even when its tail does not exist yet: walk up to
/// the deepest ancestor that exists, canonicalize it (following symlinks) and
/// re-append the missing components. A dangling symlink met on the way is
/// followed through `read_link`, so the check sees where a write would land.
/// `None` when nothing resolves; the caller refuses (fail closed).
fn resolve_existing_prefix(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut current = if path.as_os_str().is_empty() {
        std::path::PathBuf::from(".")
    } else {
        path.to_path_buf()
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut hops = 0u32;
    loop {
        if let Ok(base) = std::fs::canonicalize(&current) {
            let mut out = base;
            for component in tail.iter().rev() {
                out.push(component);
            }
            return Some(out);
        }
        if let Ok(meta) = std::fs::symlink_metadata(&current) {
            if meta.file_type().is_symlink() {
                hops += 1;
                if hops > 40 {
                    return None;
                }
                let target = std::fs::read_link(&current).ok()?;
                current = match current.parent() {
                    Some(parent) if target.is_relative() => parent.join(target),
                    _ => target,
                };
                continue;
            }
        }
        tail.push(current.file_name()?.to_os_string());
        current = match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            Some(_) => std::path::PathBuf::from("."),
            None => return None,
        };
    }
}

fn ensure_not_symlink(path: &std::path::Path, param: &str) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("{}: failed to inspect {}: {}", param, path.display(), e))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{}: refusing to follow symlink: {}",
            param,
            path.display()
        ));
    }
    Ok(())
}

pub(crate) fn get_str(args: &Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| ToolError::InvalidArgs {
            tool: "<local>".to_string(),
            reason: format!("Missing required argument: {}", key),
        })
}

/// The `glob` of a tool, matched against the name of each file: `*.rs`,
/// `*.{ts,tsx}`, `[ab]?.txt`. A pattern that cannot be read is refused: a tool
/// that ignored it would answer for every file as if it had filtered them.
fn file_name_filter(glob: Option<&str>) -> Result<Option<regex::Regex>, ToolError> {
    let Some(glob) = glob else {
        return Ok(None);
    };
    let refused = |why: String| ToolError::Exec(format!("Invalid glob '{glob}': {why}"));
    let built = globset::GlobBuilder::new(glob)
        .case_insensitive(true)
        .build()
        .map_err(|error| refused(error.kind().to_string()))?;
    regex::RegexBuilder::new(&regex_of_characters(built.regex()))
        .dot_matches_new_line(true)
        .build()
        .map(Some)
        .map_err(|error| refused(error.to_string()))
}

/// The regex of a glob, which globset writes for bytes: there `?` is one byte of
/// `é`, and its capital is another name. This is the same regex for characters,
/// with every `\xNN` byte put back in the character it was taken from.
fn regex_of_characters(of_bytes: &str) -> String {
    let source = of_bytes.strip_prefix("(?-u)").unwrap_or(of_bytes);
    let mut rest = source.as_bytes();
    let mut characters = Vec::with_capacity(rest.len());
    while let [first, tail @ ..] = rest {
        let byte = match rest {
            [b'\\', b'x', high, low, ..] => std::str::from_utf8(&[*high, *low])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok()),
            _ => None,
        };
        rest = match (byte, first, tail) {
            (Some(byte), ..) => {
                characters.push(byte);
                &rest[4..]
            }
            // An escaped character stays whole: `\\x41` is a backslash, then text.
            (None, b'\\', [escaped, after @ ..]) => {
                characters.extend([b'\\', *escaped]);
                after
            }
            _ => {
                characters.push(*first);
                tail
            }
        };
    }
    String::from_utf8(characters).unwrap_or_else(|_| of_bytes.to_string())
}

pub(crate) fn get_str_opt(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Estrae un array di stringhe da `args[key]`. Errore se la chiave
/// manca, non è un array, o non contiene almeno una stringa. Usato da
/// gui_tools / system_tools / handler che accettano `paths: []`,
/// `items: []`, ecc. Single source of truth per il pattern.
pub(crate) fn value_as_string_array(args: &Value, key: &str) -> Result<Vec<String>, String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .ok_or_else(|| format!("Missing '{}' array parameter", key))
}

fn map_err<E: std::fmt::Display>(e: E) -> ToolError {
    ToolError::Exec(e.to_string())
}

fn map_str_err(e: String) -> ToolError {
    ToolError::Exec(e)
}

fn progress(ctx: &dyn ToolCtx, tool: &str, current: u32, total: u32, item: &str) {
    ctx.event_sink().emit_tool_progress(&ToolProgress {
        tool: tool.to_string(),
        current,
        total,
        item: item.to_string(),
    });
}

fn human_bytes(size: u64) -> String {
    if size < 1024 {
        format!("{} B", size)
    } else if size < 1_048_576 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else if size < 1_073_741_824 {
        format!("{:.1} MB", size as f64 / 1_048_576.0)
    } else {
        format!("{:.2} GB", size as f64 / 1_073_741_824.0)
    }
}

fn resolve_paths_array(args: &Value, base: Option<&str>) -> Result<Vec<String>, ToolError> {
    let arr = args
        .get("paths")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ToolError::InvalidArgs {
            tool: "<local>".to_string(),
            reason: "Missing 'paths' array parameter".to_string(),
        })?;
    Ok(arr
        .iter()
        .filter_map(|v| v.as_str().map(|s| resolve_local_path(s, base)))
        .collect())
}

// ─── Handlers ────────────────────────────────────────────────────────────

pub async fn local_list(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let raw = get_str(args, "path")?;
    let path = resolve_local_path(&raw, ctx.context_local_path());
    validate_path(&path, "path").map_err(map_str_err)?;

    // TOOLS-04: count every entry (cheap, no per-entry metadata) so the agent
    // is told the real total and whether the 100-entry listing was capped,
    // mirroring remote list_files. Metadata is only read for the kept entries.
    const LIST_CAP: usize = 100;
    // An entry the listing could not read is not a zero-byte file. A dirent the
    // directory refuses to yield, and one whose metadata cannot be read, are
    // counted in `unreadable`, and the row carries the error instead of a size
    // and a type that were never learned: `is_dir: false, size: 0` reads as a
    // fact about the file, and it was a fact about the failure.
    let mut unreadable: u64 = 0;
    let mut all: Vec<std::fs::DirEntry> = Vec::new();
    for entry in std::fs::read_dir(&path).map_err(|e| {
        ToolError::Exec(format!(
            "Failed to read directory '{}' (resolved from '{}'): {}",
            path, raw, e
        ))
    })? {
        match entry {
            Ok(entry) => all.push(entry),
            Err(_) => unreadable += 1,
        }
    }
    let total = all.len();
    let truncated = total > LIST_CAP;
    let entries: Vec<Value> = all
        .into_iter()
        .take(LIST_CAP)
        .map(|e| {
            let mut row = json!({ "name": e.file_name().to_string_lossy() });
            match e.metadata() {
                Ok(meta) => {
                    row["is_dir"] = json!(meta.is_dir());
                    row["size"] = json!(meta.len());
                }
                Err(error) => {
                    unreadable += 1;
                    row["error"] = json!(error.to_string());
                }
            }
            row
        })
        .collect();

    Ok(json!({
        "entries": entries,
        "total": total,
        "truncated": truncated,
        "unreadable": unreadable,
    }))
}

pub async fn local_search(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let raw = get_str(args, "path")?;
    let path = resolve_local_path(&raw, ctx.context_local_path());
    let pattern = get_str(args, "pattern")?;
    validate_path(&path, "path").map_err(map_str_err)?;

    let pattern_lower = pattern.to_lowercase();

    let matcher: Box<dyn Fn(&str) -> bool> = if let Some(suffix) = pattern_lower.strip_prefix('*') {
        let suffix = suffix.to_string();
        Box::new(move |name: &str| name.ends_with(&suffix))
    } else if let Some(prefix) = pattern_lower.strip_suffix('*') {
        let prefix = prefix.to_string();
        Box::new(move |name: &str| name.starts_with(&prefix))
    } else if pattern_lower.contains('*') {
        let parts: Vec<String> = pattern_lower.split('*').map(String::from).collect();
        Box::new(move |name: &str| parts.iter().all(|part| name.contains(part.as_str())))
    } else {
        let pat = pattern_lower.clone();
        Box::new(move |name: &str| name.contains(&pat))
    };

    // TOOLS-04: `total` must reflect the real number of matches, not the capped
    // count, and `truncated` must flag when the 100-result cap was hit, so the
    // agent never reasons over a partial listing as if it were complete.
    const SEARCH_CAP: usize = 100;
    // Same reading as `local_list`: a name that could not be read is reported,
    // not rendered as an empty file. A dirent the directory refuses to yield
    // cannot be matched against the pattern either, so it is counted even
    // though nothing can say whether it would have matched.
    let mut unreadable: u64 = 0;
    let mut all_matches: Vec<std::fs::DirEntry> = Vec::new();
    for entry in std::fs::read_dir(&path).map_err(|e| {
        ToolError::Exec(format!(
            "Failed to read directory '{}' (resolved from '{}'): {}",
            path, raw, e
        ))
    })? {
        match entry {
            Ok(entry) if matcher(&entry.file_name().to_string_lossy().to_lowercase()) => {
                all_matches.push(entry)
            }
            Ok(_) => {}
            Err(_) => unreadable += 1,
        }
    }
    let total = all_matches.len();
    let truncated = total > SEARCH_CAP;
    let results: Vec<Value> = all_matches
        .into_iter()
        .take(SEARCH_CAP)
        .map(|e| {
            let mut row = json!({ "name": e.file_name().to_string_lossy() });
            match e.metadata() {
                Ok(meta) => {
                    row["is_dir"] = json!(meta.is_dir());
                    row["size"] = json!(meta.len());
                }
                Err(error) => {
                    unreadable += 1;
                    row["error"] = json!(error.to_string());
                }
            }
            row
        })
        .collect();

    Ok(json!({
        "results": results,
        "total": total,
        "truncated": truncated,
        "unreadable": unreadable,
    }))
}

pub async fn local_read(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = resolve_local_path(&get_str(args, "path")?, ctx.context_local_path());
    validate_path(&path, "path").map_err(map_str_err)?;

    let meta = std::fs::metadata(&path)
        .map_err(|e| ToolError::Exec(format!("Failed to stat file: {}", e)))?;
    if meta.len() > 10_485_760 {
        return Err(ToolError::Exec(format!(
            "File too large for local_read: {:.1} MB (max 10 MB)",
            meta.len() as f64 / 1_048_576.0
        )));
    }

    let max_bytes: usize = 5120;
    let file_size = meta.len() as usize;
    let read_size = std::cmp::min(file_size, max_bytes);
    let mut file = std::fs::File::open(&path)
        .map_err(|e| ToolError::Exec(format!("Failed to open file: {}", e)))?;
    let mut buf = vec![0u8; read_size];
    use std::io::Read;
    file.read_exact(&mut buf)
        .map_err(|e| ToolError::Exec(format!("Failed to read file: {}", e)))?;

    let truncated = file_size > max_bytes;
    let content = String::from_utf8_lossy(&buf).to_string();

    Ok(json!({
        "content": content,
        "size": file_size,
        "truncated": truncated,
    }))
}

pub async fn local_write(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = resolve_local_path(&get_str(args, "path")?, ctx.context_local_path());
    let content = get_str(args, "content")?;
    validate_path(&path, "path").map_err(map_str_err)?;

    std::fs::write(&path, &content)
        .map_err(|e| ToolError::Exec(format!("Failed to write file: {}", e)))?;

    Ok(json!({
        "success": true,
        "message": format!("Written {} bytes to {}", content.len(), path),
    }))
}

pub async fn local_mkdir(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = resolve_local_path(&get_str(args, "path")?, ctx.context_local_path());
    validate_path(&path, "path").map_err(map_str_err)?;

    std::fs::create_dir_all(&path)
        .map_err(|e| ToolError::Exec(format!("Failed to create directory: {}", e)))?;

    Ok(json!({
        "success": true,
        "message": format!("Created directory {}", path),
    }))
}

/// File tags are keyed by path: carry them with a rename or move the agent
/// made. Only the GUI has the tag database; elsewhere this does nothing.
fn tags_follow_move(ctx: &dyn ToolCtx, from: &str, to: &str) {
    if let Some(app) = ctx.tauri_app_handle() {
        crate::file_tags::follow_move(&app, from, to);
    }
}

/// Drop the file tags of what a delete removed (GUI only, as above).
fn tags_follow_delete(ctx: &dyn ToolCtx, path: &str) {
    if let Some(app) = ctx.tauri_app_handle() {
        crate::file_tags::follow_delete(&app, path);
    }
}

pub async fn local_delete(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = resolve_local_path(&get_str(args, "path")?, ctx.context_local_path());
    validate_path(&path, "path").map_err(map_str_err)?;

    if is_dangerous_root(&path) {
        return Err(ToolError::Denied(format!(
            "Refusing to delete dangerous path: {}",
            path
        )));
    }

    let meta =
        std::fs::metadata(&path).map_err(|e| ToolError::Exec(format!("Path not found: {}", e)))?;
    if meta.is_dir() {
        if let Some(protected) = protected_location_within(&path) {
            return Err(ToolError::Denied(format!(
                "Refusing to delete {}: it contains the protected path {}",
                path, protected
            )));
        }
    }
    let removed = if meta.is_dir() {
        std::fs::remove_dir_all(&path)
            .map_err(|e| ToolError::Exec(format!("Failed to delete directory: {}", e)))
    } else {
        std::fs::remove_file(&path)
            .map_err(|e| ToolError::Exec(format!("Failed to delete file: {}", e)))
    };
    // remove_dir_all can fail half way: forget the tags of whatever is gone.
    tags_follow_delete(ctx, &path);
    removed?;

    Ok(json!({
        "success": true,
        "message": format!("Deleted {}", path),
    }))
}

pub async fn local_rename(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let base = ctx.context_local_path();
    let from = resolve_local_path(&get_str(args, "from")?, base);
    let to = resolve_local_path(&get_str(args, "to")?, base);
    validate_path(&from, "from").map_err(map_str_err)?;
    validate_path(&to, "to").map_err(map_str_err)?;
    if let Some(reason) = refuses_relocation(&from, &to) {
        return Err(ToolError::Denied(reason));
    }

    std::fs::rename(&from, &to).map_err(|e| ToolError::Exec(format!("Failed to rename: {}", e)))?;
    tags_follow_move(ctx, &from, &to);

    Ok(json!({
        "success": true,
        "message": format!("Renamed {} to {}", from, to),
    }))
}

pub async fn local_move_files(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let base = ctx.context_local_path();
    let paths = resolve_paths_array(args, base)?;
    let destination = resolve_local_path(&get_str(args, "destination")?, base);
    validate_path(&destination, "destination").map_err(map_str_err)?;

    if paths.is_empty() {
        return Err(ToolError::InvalidArgs {
            tool: "local_move_files".into(),
            reason: "'paths' array is empty".into(),
        });
    }

    std::fs::create_dir_all(&destination)
        .map_err(|e| ToolError::Exec(format!("Failed to create destination directory: {}", e)))?;

    let mut moved = Vec::new();
    let mut errors = Vec::new();
    let total = paths.len();

    for (idx, source) in paths.iter().enumerate() {
        if let Err(e) = validate_path(source, "path") {
            errors.push(json!({ "file": source, "error": e }));
            continue;
        }
        let filename = std::path::Path::new(source)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        let dest_path = format!("{}/{}", destination.trim_end_matches('/'), filename);
        // The destination folder passing says nothing of the child the move
        // writes (deep scan item 25: a folder named `.ssh` into the home).
        if let Err(e) = validate_path(&dest_path, "destination") {
            errors.push(json!({ "file": source, "error": e }));
            continue;
        }
        if let Some(reason) = refuses_relocation(source, &dest_path) {
            errors.push(json!({ "file": source, "error": reason }));
            continue;
        }

        progress(
            ctx,
            "local_move_files",
            idx as u32 + 1,
            total as u32,
            &filename,
        );

        let outcome = std::fs::rename(source, &dest_path).or_else(|_| {
            std::fs::copy(source, &dest_path).and_then(|_| std::fs::remove_file(source))
        });
        match outcome {
            Ok(_) => {
                tags_follow_move(ctx, source, &dest_path);
                moved.push(filename);
            }
            Err(e) => errors.push(json!({ "file": filename, "error": e.to_string() })),
        }
    }

    Ok(json!({
        "moved": moved.len(),
        "failed": errors.len(),
        "total": total,
        "files": moved,
        "errors": errors,
    }))
}

pub async fn local_batch_rename(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let base = ctx.context_local_path();
    let paths = resolve_paths_array(args, base)?;
    let mode = get_str(args, "mode")?;

    if paths.is_empty() {
        return Err(ToolError::InvalidArgs {
            tool: "local_batch_rename".into(),
            reason: "'paths' array is empty".into(),
        });
    }

    fn split_name_ext(name: &str, is_dir: bool) -> (&str, &str) {
        if is_dir {
            return (name, "");
        }
        match name.rfind('.') {
            Some(pos) if pos > 0 => (&name[..pos], &name[pos..]),
            _ => (name, ""),
        }
    }

    let mut renames: Vec<(String, String)> = Vec::new();
    let mut errors = Vec::new();

    for (idx, source) in paths.iter().enumerate() {
        if let Err(e) = validate_path(source, "path") {
            errors.push(json!({ "file": source, "error": e }));
            continue;
        }
        let src_path = std::path::Path::new(source);
        let filename = src_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let is_dir = src_path.is_dir();
        let (name_no_ext, ext) = split_name_ext(&filename, is_dir);

        let new_name = match mode.as_str() {
            "find_replace" => {
                let find = get_str_opt(args, "find").unwrap_or_default();
                let replace_with = get_str_opt(args, "replace").unwrap_or_default();
                let case_sensitive = args
                    .get("case_sensitive")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if find.is_empty() {
                    filename.clone()
                } else if case_sensitive {
                    filename.replace(&find, &replace_with)
                } else {
                    // Matched on the name itself: offsets found in a lowercased
                    // copy do not hold in the name when lowercasing changes a
                    // character's length (`İ` is two bytes, `i̇` three), and
                    // slicing there panicked or cut the wrong text.
                    match regex::RegexBuilder::new(&regex::escape(&find))
                        .case_insensitive(true)
                        .build()
                    {
                        Ok(pattern) => pattern
                            .replace_all(&filename, regex::NoExpand(&replace_with))
                            .into_owned(),
                        Err(error) => {
                            errors.push(json!({ "file": filename, "error": error.to_string() }));
                            continue;
                        }
                    }
                }
            }
            "add_prefix" => {
                let prefix = get_str_opt(args, "prefix").unwrap_or_default();
                format!("{}{}", prefix, filename)
            }
            "add_suffix" => {
                let suffix = get_str_opt(args, "suffix").unwrap_or_default();
                format!("{}{}{}", name_no_ext, suffix, ext)
            }
            "sequential" => {
                let base_name =
                    get_str_opt(args, "base_name").unwrap_or_else(|| "file".to_string());
                let start_number = args
                    .get("start_number")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1);
                let padding = args.get("padding").and_then(|v| v.as_u64()).unwrap_or(2) as usize;
                let num = start_number + idx as u64;
                format!("{}_{:0>width$}{}", base_name, num, ext, width = padding)
            }
            _ => {
                errors.push(
                    json!({ "file": filename, "error": format!("Unknown rename mode: {}", mode) }),
                );
                continue;
            }
        };

        if new_name != filename && !new_name.trim().is_empty() {
            // A generated name is one name in the same folder: a separator,
            // `.` or `..` would move the file elsewhere (deep scan item 24).
            // A backslash separates only on Windows: on Unix `report\\2026.txt`
            // is one name of the same folder.
            if new_name.contains('/')
                || (cfg!(windows) && new_name.contains('\\'))
                || matches!(new_name.trim(), "." | "..")
            {
                errors.push(json!({
                    "file": filename,
                    "error": format!("The new name '{}' is not a single file name", new_name),
                }));
                continue;
            }
            let parent = src_path.parent().unwrap_or(std::path::Path::new("/"));
            let dest = parent.join(&new_name).to_string_lossy().to_string();
            if let Err(e) = validate_path(&dest, "destination") {
                errors.push(json!({ "file": filename, "error": e }));
                continue;
            }
            // A renamed folder carries what it holds (`~/.config` renamed
            // took `~/.config/aeroftp` along).
            if let Some(reason) = refuses_relocation(source, &dest) {
                errors.push(json!({ "file": filename, "error": reason }));
                continue;
            }
            renames.push((source.clone(), dest));
        }
    }

    let new_names: Vec<&str> = renames.iter().map(|(_, d)| d.as_str()).collect();
    let mut seen = std::collections::HashSet::new();
    for name in &new_names {
        if !seen.insert(*name) {
            return Err(ToolError::Exec(format!(
                "Naming conflict detected: multiple files would be renamed to '{}'",
                name
            )));
        }
    }

    let mut renamed = Vec::new();
    let total = renames.len();
    for (idx, (from, to)) in renames.iter().enumerate() {
        let filename = std::path::Path::new(from)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        progress(
            ctx,
            "local_batch_rename",
            idx as u32 + 1,
            total as u32,
            &filename,
        );
        match std::fs::rename(from, to) {
            Ok(_) => {
                tags_follow_move(ctx, from, to);
                renamed.push(json!({ "from": from, "to": to }));
            }
            Err(e) => errors.push(json!({ "file": from, "error": e.to_string() })),
        }
    }

    Ok(json!({
        "renamed": renamed.len(),
        "failed": errors.len(),
        "total": paths.len(),
        "renames": renamed,
        "errors": errors,
    }))
}

pub async fn local_copy_files(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let base = ctx.context_local_path();
    let paths = resolve_paths_array(args, base)?;
    let destination = resolve_local_path(&get_str(args, "destination")?, base);
    validate_path(&destination, "destination").map_err(map_str_err)?;

    if paths.is_empty() {
        return Err(ToolError::InvalidArgs {
            tool: "local_copy_files".into(),
            reason: "'paths' array is empty".into(),
        });
    }

    let dest_path = std::path::Path::new(&destination);
    if paths.len() == 1 && dest_path.extension().is_some() && !dest_path.is_dir() {
        let source = &paths[0];
        validate_path(source, "path").map_err(map_str_err)?;
        ensure_not_symlink(std::path::Path::new(source), "path").map_err(map_str_err)?;
        std::fs::copy(source, &destination).map_err(|e| {
            ToolError::Exec(format!(
                "Failed to copy {} to {}: {}",
                source, destination, e
            ))
        })?;
        let filename = dest_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| destination.clone());
        return Ok(json!({
            "copied": 1,
            "failed": 0,
            "total": 1,
            "files": [filename],
            "errors": [],
        }));
    }

    std::fs::create_dir_all(&destination)
        .map_err(|e| ToolError::Exec(format!("Failed to create destination directory: {}", e)))?;

    // The protected locations are read again at every folder the copy enters,
    // so `~/.ssh` retargeted while the copy runs is seen from the next folder
    // on; within one folder its entries share that reading.
    fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<u64, String> {
        ensure_not_symlink(src, "path")?;
        std::fs::create_dir_all(dst)
            .map_err(|e| format!("Failed to create dir {}: {}", dst.display(), e))?;
        #[cfg(test)]
        copy_folder_entered(dst);
        let policy = PathPolicy::current();
        let mut count = 0u64;
        for entry in std::fs::read_dir(src)
            .map_err(|e| format!("Failed to read dir {}: {}", src.display(), e))?
        {
            let entry = entry.map_err(|e| e.to_string())?;
            let src_path = entry.path();
            let dst_path = dst.join(entry.file_name());
            ensure_not_symlink(&src_path, "path")?;
            policy.check(&src_path.to_string_lossy(), "path")?;
            // Every file the copy writes, not only the destination folder
            // (deep scan item 25).
            policy.check(&dst_path.to_string_lossy(), "destination")?;
            if src_path.is_dir() {
                count += copy_dir_recursive(&src_path, &dst_path)?;
            } else {
                std::fs::copy(&src_path, &dst_path)
                    .map_err(|e| format!("Failed to copy {}: {}", src_path.display(), e))?;
                count += 1;
            }
        }
        Ok(count)
    }

    let mut copied = Vec::new();
    let mut errors = Vec::new();
    let total = paths.len();

    for (idx, source) in paths.iter().enumerate() {
        if let Err(e) = validate_path(source, "path") {
            errors.push(json!({ "file": source, "error": e }));
            continue;
        }
        let src_path = std::path::Path::new(source);
        if let Err(e) = ensure_not_symlink(src_path, "path") {
            errors.push(json!({ "file": source, "error": e }));
            continue;
        }
        let filename = src_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        let dest_path_str = format!("{}/{}", destination.trim_end_matches('/'), filename);
        if let Err(e) = validate_path(&dest_path_str, "destination") {
            errors.push(json!({ "file": filename, "error": e }));
            continue;
        }

        progress(
            ctx,
            "local_copy_files",
            idx as u32 + 1,
            total as u32,
            &filename,
        );

        if src_path.is_dir() {
            match copy_dir_recursive(src_path, std::path::Path::new(&dest_path_str)) {
                Ok(_) => copied.push(filename),
                Err(e) => errors.push(json!({ "file": filename, "error": e })),
            }
        } else {
            match std::fs::copy(source, &dest_path_str) {
                Ok(_) => copied.push(filename),
                Err(e) => errors.push(json!({ "file": filename, "error": e.to_string() })),
            }
        }
    }

    Ok(json!({
        "copied": copied.len(),
        "failed": errors.len(),
        "total": total,
        "files": copied,
        "errors": errors,
    }))
}

pub async fn local_trash(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let base = ctx.context_local_path();
    let paths = resolve_paths_array(args, base)?;

    if paths.is_empty() {
        return Err(ToolError::InvalidArgs {
            tool: "local_trash".into(),
            reason: "'paths' array is empty".into(),
        });
    }

    let mut trashed = Vec::new();
    let mut errors = Vec::new();
    let total = paths.len();

    for (idx, path) in paths.iter().enumerate() {
        if let Err(e) = validate_path(path, "path") {
            errors.push(json!({ "file": path, "error": e }));
            continue;
        }
        if let Some(reason) = takes_protected(path) {
            errors.push(json!({ "file": path, "error": reason }));
            continue;
        }
        let filename = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.clone());

        progress(ctx, "local_trash", idx as u32 + 1, total as u32, &filename);

        // Same guard as the GUI command, with the home-trash copy never
        // allowed: the agent cannot ask the user whether copying a whole
        // tree into the home folder is what they meant.
        let owned = path.clone();
        let outcome =
            tokio::task::spawn_blocking(move || crate::filesystem::trash_blocking(&owned, false))
                .await
                .unwrap_or_else(|e| Err(format!("Trash task failed: {e}")));
        match outcome {
            Ok(()) => trashed.push(filename),
            Err(e) => errors.push(json!({ "file": filename, "error": e })),
        }
    }

    Ok(json!({
        "trashed": trashed.len(),
        "failed": errors.len(),
        "total": total,
        "files": trashed,
        "errors": errors,
    }))
}

pub async fn local_file_info(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = resolve_local_path(&get_str(args, "path")?, ctx.context_local_path());
    validate_path(&path, "path").map_err(map_str_err)?;

    let p = std::path::Path::new(&path);
    let meta = std::fs::symlink_metadata(&path)
        .map_err(|e| ToolError::Exec(format!("Failed to stat: {}", e)))?;

    let mut info = json!({
        "path": path,
        "name": p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        "size": meta.len(),
        "is_file": meta.is_file(),
        "is_dir": meta.is_dir(),
        "is_symlink": meta.is_symlink(),
        "readonly": meta.permissions().readonly(),
    });

    if let Ok(modified) = meta.modified() {
        if let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) {
            info["modified"] = json!(dur.as_secs());
        }
    }
    if let Ok(created) = meta.created() {
        if let Ok(dur) = created.duration_since(std::time::UNIX_EPOCH) {
            info["created"] = json!(dur.as_secs());
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        info["permissions_octal"] = json!(format!("{:o}", meta.mode()));
        info["uid"] = json!(meta.uid());
        info["gid"] = json!(meta.gid());
    }

    if meta.is_file() {
        if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
            let mime = match ext.to_lowercase().as_str() {
                "pdf" => "application/pdf",
                "txt" => "text/plain",
                "html" | "htm" => "text/html",
                "css" => "text/css",
                "js" => "text/javascript",
                "json" => "application/json",
                "xml" => "application/xml",
                "zip" => "application/zip",
                "7z" => "application/x-7z-compressed",
                "tar" => "application/x-tar",
                "gz" => "application/gzip",
                "png" => "image/png",
                "jpg" | "jpeg" => "image/jpeg",
                "gif" => "image/gif",
                "svg" => "image/svg+xml",
                "mp3" => "audio/mpeg",
                "mp4" => "video/mp4",
                "rs" => "text/x-rust",
                "ts" | "tsx" => "text/typescript",
                "py" => "text/x-python",
                _ => "application/octet-stream",
            };
            info["mime_type"] = json!(mime);
        }
    }

    Ok(info)
}

/// Size of a local folder for AeroAgent: bytes, files and folders, with what
/// could not be read and whether the entry cap cut the walk short.
pub async fn local_disk_usage(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = resolve_local_path(&get_str(args, "path")?, ctx.context_local_path());
    validate_path(&path, "path").map_err(map_str_err)?;

    let p = std::path::Path::new(&path);
    if !p.is_dir() {
        return Err(ToolError::Exec(format!(
            "Path is not a directory: {}",
            path
        )));
    }

    // The engine the app's folder Properties uses (a parallel walk, each file
    // once), under this tool's own entry cap. A total that leaves out a
    // directory it could not open, or a file whose size it could not read, is
    // smaller than the tree and says nothing about it: both are counted, and
    // the cap is reported, so the number reads as a lower bound.
    const MAX_ENTRIES: u64 = 500_000;
    let path_for_walk = path.clone();
    tokio::task::spawn_blocking(move || {
        let limits = crate::folder_size::Limits {
            max_entries: MAX_ENTRIES,
            ..Default::default()
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let size = crate::folder_size::scan(
            std::path::Path::new(&path_for_walk),
            limits,
            &cancel,
            |_| {},
        )
        .map_err(ToolError::Exec)?;
        Ok(json!({
            "path": path_for_walk,
            "total_bytes": size.total_bytes,
            "total_human": format!("{:.1} MB", size.total_bytes as f64 / 1_048_576.0),
            "file_count": size.file_count,
            "dir_count": size.dir_count,
            "unreadable": size.unreadable_dirs + size.unreadable_files,
            "truncated": size.capped,
        }))
    })
    .await
    .map_err(|e| ToolError::Exec(format!("local_disk_usage task failed: {}", e)))?
}

pub async fn local_find_duplicates(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = resolve_local_path(&get_str(args, "path")?, ctx.context_local_path());
    validate_path(&path, "path").map_err(map_str_err)?;
    let min_size = args
        .get("min_size")
        .and_then(|v| v.as_u64())
        .unwrap_or(1024);

    // Phase 3: support similarity (exact | non-identical). Default exact for full back-compat.
    // In exact we now delegate to engine (BLAKE3 unified, no more MD5 in this path).
    // Non-identical delegates to shared engine (pHash / SimHash / TLSH).
    let similarity = get_str_opt(args, "similarity").unwrap_or_else(|| "exact".to_string());
    let sim_mode = SimilarityMode::parse(&similarity);
    let distance = args
        .get("distance")
        .and_then(|v| v.as_u64())
        .map(|d| d as u32);

    let p = std::path::Path::new(&path);
    if !p.is_dir() {
        return Err(ToolError::Exec(format!(
            "Path is not a directory: {}",
            path
        )));
    }

    let path_for_scan = path.clone();
    tokio::task::spawn_blocking(move || -> Result<Value, ToolError> {
        let (engine_groups, health) = crate::dedupe::find_similar_in_dir_checked(
            std::path::Path::new(&path_for_scan),
            sim_mode,
            distance,
            Some(min_size),
        )
        .map_err(ToolError::Exec)?;

        let mut duplicates: Vec<Value> = Vec::new();
        for g in engine_groups {
            let count = g.files.len() as u64;
            if count < 2 {
                continue;
            }
            let wasted = g.size * (count - 1);
            let mut entry = json!({
                "size": g.size,
                "count": count,
                "wasted_bytes": wasted,
                "files": g.files,
            });
            if let Some(h) = &g.hash {
                entry["hash"] = json!(h);
            }
            if let Some(d) = g.distance {
                entry["distance"] = json!(d);
            }
            if let Some(m) = &g.modality {
                entry["modality"] = json!(m);
            }
            duplicates.push(entry);
        }

        duplicates.sort_by(|a, b| {
            let wa = a["wasted_bytes"].as_u64().unwrap_or(0);
            let wb = b["wasted_bytes"].as_u64().unwrap_or(0);
            wb.cmp(&wa)
        });

        let total_wasted: u64 = duplicates
            .iter()
            .map(|d| d["wasted_bytes"].as_u64().unwrap_or(0))
            .sum();

        // This list is the one an agent deletes from, so an empty answer has to
        // be readable as "nothing matched" and never as "nothing was left out".
        // The two counters are always present, zero included: a caller that has
        // to check for a missing key will not check.
        let mut resp = json!({
            "groups": duplicates.len(),
            "total_wasted_bytes": total_wasted,
            "total_wasted_human": format!("{:.1} MB", total_wasted as f64 / 1_048_576.0),
            "duplicates": duplicates,
            "similarity": sim_mode.as_str(),
            "unreadable": health.unreadable,
            "truncated": health.truncated,
        });
        if let Some(d) = distance {
            resp["distance"] = json!(d);
        }

        Ok(resp)
    })
    .await
    .map_err(|e| ToolError::Exec(format!("local_find_duplicates task failed: {}", e)))?
}

pub async fn local_edit(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = resolve_local_path(&get_str(args, "path")?, ctx.context_local_path());
    let find = get_str(args, "find")?;
    let replace = get_str(args, "replace")?;
    let replace_all = args
        .get("replace_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    validate_path(&path, "path").map_err(map_str_err)?;

    let mut content = std::fs::read_to_string(&path)
        .map_err(|e| ToolError::Exec(format!("Failed to read file: {}", e)))?;

    if content.starts_with('\u{FEFF}') {
        content = content.strip_prefix('\u{FEFF}').unwrap().to_string();
    }

    let occurrences = content.matches(&find).count();
    if occurrences == 0 {
        return Ok(json!({
            "success": false,
            "message": "String not found in file",
            "occurrences": 0,
        }));
    }

    let new_content = if replace_all {
        content.replace(&find, &replace)
    } else {
        content.replacen(&find, &replace, 1)
    };

    std::fs::write(&path, &new_content).map_err(map_err)?;

    let replaced = if replace_all { occurrences } else { 1 };
    Ok(json!({
        "success": true,
        "message": format!("Replaced {} occurrence(s) in {}", replaced, path),
        "occurrences": occurrences,
        "replaced": replaced,
    }))
}

pub async fn local_grep(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = get_str(args, "path")?;
    let pattern = get_str(args, "pattern")?;
    validate_path(&path, "path").map_err(map_str_err)?;

    let glob_filter = get_str_opt(args, "glob");
    let max_results = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .unwrap_or(50) as usize;
    let context_lines = args
        .get("context_lines")
        .and_then(|v| v.as_u64())
        .unwrap_or(2) as usize;
    let case_sensitive = args
        .get("case_sensitive")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let re = if case_sensitive {
        regex::Regex::new(&pattern)
    } else {
        regex::RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .build()
    }
    .map_err(|e| ToolError::Exec(format!("Invalid regex: {}", e)))?;

    let base_path = std::path::Path::new(&path);
    if !base_path.is_dir() {
        return Err(ToolError::Exec(format!("Not a directory: {}", path)));
    }

    let name_filter = file_name_filter(glob_filter.as_deref())?;

    let path_for_grep = path.clone();
    let pattern_for_result = pattern.clone();
    tokio::task::spawn_blocking(move || -> Result<Value, ToolError> {
        let base_path = std::path::Path::new(&path_for_grep);
        let mut matches: Vec<Value> = Vec::new();
        let mut files_searched: u32 = 0;
        const MAX_FILE_SIZE: u64 = 10_485_760;

        // "No match" has to mean the file was read and did not match. A file the
        // walk could not reach, could not stat or could not open was never
        // searched, and is counted instead of being folded into the same answer.
        // A binary file or one that is not UTF-8 is not an error: it was read,
        // and this tool does not search it.
        let mut unreadable: u64 = 0;

        let policy = PathPolicy::current();
        for entry in walkdir::WalkDir::new(&path_for_grep)
            .follow_links(false)
            .into_iter()
            // A protected folder below the root is never read (deep scan item 26).
            .filter_entry(|entry| entry.depth() == 0 || !policy.refuses(entry.path()))
        {
            if matches.len() >= max_results {
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            let entry_path = entry.path();
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            if !meta.is_file() || meta.len() > MAX_FILE_SIZE {
                continue;
            }

            if let Some(ref filter) = name_filter {
                if let Some(name) = entry_path.file_name().and_then(|n| n.to_str()) {
                    if !filter.is_match(name) {
                        continue;
                    }
                }
            }

            let bytes = match std::fs::read(entry_path) {
                Ok(b) => b,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            };
            let check_len = bytes.len().min(8192);
            if bytes[..check_len].contains(&0) {
                continue;
            }

            let content = match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(_) => continue,
            };
            files_searched += 1;

            let lines: Vec<&str> = content.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                if matches.len() >= max_results {
                    break;
                }
                if re.is_match(line) {
                    let rel = entry_path
                        .strip_prefix(base_path)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| entry_path.to_string_lossy().to_string());

                    let ctx_before: Vec<&str> = lines[i.saturating_sub(context_lines)..i].to_vec();
                    let ctx_after: Vec<&str> =
                        lines[(i + 1)..lines.len().min(i + 1 + context_lines)].to_vec();

                    matches.push(json!({
                        "file": rel,
                        "line_number": i + 1,
                        "line": line.chars().take(500).collect::<String>(),
                        "context_before": ctx_before,
                        "context_after": ctx_after,
                    }));
                }
            }
        }

        Ok(json!({
            "success": true,
            "pattern": pattern_for_result,
            "total_matches": matches.len(),
            "files_searched": files_searched,
            "unreadable": unreadable,
            "matches": matches,
        }))
    })
    .await
    .map_err(|e| ToolError::Exec(format!("local_grep task failed: {}", e)))?
}

pub async fn local_head(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = get_str(args, "path")?;
    validate_path(&path, "path").map_err(map_str_err)?;
    let num_lines = args
        .get("lines")
        .and_then(|v| v.as_u64())
        .unwrap_or(20)
        .min(500) as usize;

    let p = std::path::Path::new(&path);
    if !p.is_file() {
        return Err(ToolError::Exec(format!("Not a file: {}", path)));
    }
    let meta =
        std::fs::metadata(&path).map_err(|e| ToolError::Exec(format!("Failed to stat: {}", e)))?;
    if meta.len() > 52_428_800 {
        return Err(ToolError::Exec("File too large (max 50MB)".to_string()));
    }

    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(&path)
        .map_err(|e| ToolError::Exec(format!("Failed to open: {}", e)))?;
    let reader = BufReader::new(file);
    let mut result_lines: Vec<String> = Vec::new();
    let mut total_lines: usize = 0;

    for line in reader.lines() {
        total_lines += 1;
        if result_lines.len() < num_lines {
            match line {
                Ok(l) => result_lines.push(l),
                Err(_) => result_lines.push("[binary data]".to_string()),
            }
        } else if line.is_err() {
            continue;
        }
    }

    let content = result_lines.join("\n");
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    Ok(json!({
        "success": true,
        "content": content,
        "lines_read": result_lines.len(),
        "total_lines": total_lines,
        "file_name": name,
    }))
}

pub async fn local_tail(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = get_str(args, "path")?;
    validate_path(&path, "path").map_err(map_str_err)?;
    let num_lines = args
        .get("lines")
        .and_then(|v| v.as_u64())
        .unwrap_or(20)
        .min(500) as usize;

    let p = std::path::Path::new(&path);
    if !p.is_file() {
        return Err(ToolError::Exec(format!("Not a file: {}", path)));
    }
    let meta =
        std::fs::metadata(&path).map_err(|e| ToolError::Exec(format!("Failed to stat: {}", e)))?;
    if meta.len() > 52_428_800 {
        return Err(ToolError::Exec("File too large (max 50MB)".to_string()));
    }

    let content = std::fs::read_to_string(&path)
        .map_err(|e| ToolError::Exec(format!("Failed to read: {}", e)))?;
    let all_lines: Vec<&str> = content.lines().collect();
    let total_lines = all_lines.len();
    let start = total_lines.saturating_sub(num_lines);
    let result_lines: Vec<&str> = all_lines[start..].to_vec();
    let result_content = result_lines.join("\n");
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    Ok(json!({
        "success": true,
        "content": result_content,
        "lines_read": result_lines.len(),
        "total_lines": total_lines,
        "file_name": name,
    }))
}

pub async fn local_stat_batch(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let paths = args
        .get("paths")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ToolError::InvalidArgs {
            tool: "local_stat_batch".into(),
            reason: "Missing 'paths' array".into(),
        })?;

    if paths.len() > 100 {
        return Err(ToolError::InvalidArgs {
            tool: "local_stat_batch".into(),
            reason: format!("Too many paths: {} (max 100)", paths.len()),
        });
    }

    let base = ctx.context_local_path();
    let mut files: Vec<Value> = Vec::new();

    for p in paths.iter().filter_map(|v| v.as_str()) {
        let resolved = resolve_local_path(p, base);
        if let Err(err) = validate_path(&resolved, "path") {
            files.push(json!({
                "path": resolved,
                "exists": false,
                "error": err,
            }));
            continue;
        }
        let path = std::path::Path::new(&resolved);
        if let Ok(meta) = std::fs::metadata(path) {
            let size = meta.len();
            let modified = meta.modified().ok().map(|t| {
                let datetime: chrono::DateTime<chrono::Local> = t.into();
                datetime.format("%Y-%m-%d %H:%M:%S").to_string()
            });
            let is_file = meta.is_file();
            let is_dir = meta.is_dir();
            #[cfg(unix)]
            let permissions = {
                use std::os::unix::fs::PermissionsExt;
                format!("{:o}", meta.permissions().mode() & 0o777)
            };
            #[cfg(not(unix))]
            let permissions = if meta.permissions().readonly() {
                "r--"
            } else {
                "rw-"
            }
            .to_string();

            let size_human = human_bytes(size);

            files.push(json!({
                "path": resolved,
                "name": path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                "size": size,
                "size_human": size_human,
                "modified": modified,
                "is_file": is_file,
                "is_dir": is_dir,
                "permissions": permissions,
                "exists": true,
            }));
        } else {
            files.push(json!({
                "path": resolved,
                "name": path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                "exists": false,
            }));
        }
    }

    let total = files.len();
    Ok(json!({
        "success": true,
        "files": files,
        "total": total,
    }))
}

pub async fn local_diff(_ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path_a = get_str(args, "path_a")?;
    let path_b = get_str(args, "path_b")?;
    validate_path(&path_a, "path_a").map_err(map_str_err)?;
    validate_path(&path_b, "path_b").map_err(map_str_err)?;
    let context_lines = args
        .get("context_lines")
        .and_then(|v| v.as_u64())
        .unwrap_or(3) as usize;

    const MAX_DIFF_SIZE: u64 = 5_242_880;

    let meta_a =
        std::fs::metadata(&path_a).map_err(|e| ToolError::Exec(format!("path_a: {}", e)))?;
    let meta_b =
        std::fs::metadata(&path_b).map_err(|e| ToolError::Exec(format!("path_b: {}", e)))?;

    if !meta_a.is_file() {
        return Err(ToolError::Exec(format!("Not a file: {}", path_a)));
    }
    if !meta_b.is_file() {
        return Err(ToolError::Exec(format!("Not a file: {}", path_b)));
    }
    if meta_a.len() > MAX_DIFF_SIZE {
        return Err(ToolError::Exec(format!(
            "File A too large: {:.1} MB (max 5MB)",
            meta_a.len() as f64 / 1_048_576.0
        )));
    }
    if meta_b.len() > MAX_DIFF_SIZE {
        return Err(ToolError::Exec(format!(
            "File B too large: {:.1} MB (max 5MB)",
            meta_b.len() as f64 / 1_048_576.0
        )));
    }

    let content_a = std::fs::read_to_string(&path_a)
        .map_err(|e| ToolError::Exec(format!("Failed to read file A: {}", e)))?;
    let content_b = std::fs::read_to_string(&path_b)
        .map_err(|e| ToolError::Exec(format!("Failed to read file B: {}", e)))?;

    let diff = similar::TextDiff::from_lines(&content_a, &content_b);
    let unified = diff
        .unified_diff()
        .context_radius(context_lines)
        .header(&path_a, &path_b)
        .to_string();

    let mut additions: usize = 0;
    let mut deletions: usize = 0;
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => additions += 1,
            similar::ChangeTag::Delete => deletions += 1,
            _ => {}
        }
    }

    let name_a = std::path::Path::new(&path_a)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let name_b = std::path::Path::new(&path_b)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    Ok(json!({
        "success": true,
        "diff": unified,
        "identical": additions == 0 && deletions == 0,
        "stats": {
            "additions": additions,
            "deletions": deletions,
            "file_a": name_a,
            "file_b": name_b,
        },
    }))
}

pub async fn local_tree(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let raw = get_str(args, "path")?;
    let path = resolve_local_path(&raw, ctx.context_local_path());
    validate_path(&path, "path").map_err(map_str_err)?;
    let max_depth = args
        .get("max_depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(3)
        .min(10) as usize;
    let show_hidden = args
        .get("show_hidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let glob_filter = get_str_opt(args, "glob");

    let base_path = std::path::Path::new(&path);
    if !base_path.is_dir() {
        return Err(ToolError::Exec(format!(
            "Not a directory: '{}' (resolved from '{}')",
            path, raw
        )));
    }

    let name_filter = file_name_filter(glob_filter.as_deref())?;

    const MAX_ENTRIES: usize = 1000;
    let mut tree_lines: Vec<String> = Vec::new();
    let mut file_count: u32 = 0;
    let mut dir_count: u32 = 0;
    let mut total_size: u64 = 0;

    let root_name = base_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.clone());
    tree_lines.push(format!("{}/", root_name));

    #[allow(clippy::too_many_arguments)]
    fn build_tree(
        dir: &std::path::Path,
        prefix: &str,
        depth: usize,
        max_depth: usize,
        show_hidden: bool,
        name_filter: &Option<regex::Regex>,
        lines: &mut Vec<String>,
        file_count: &mut u32,
        dir_count: &mut u32,
        total_size: &mut u64,
        unreadable: &mut u64,
        max_entries: usize,
    ) {
        if depth >= max_depth || lines.len() >= max_entries {
            return;
        }
        // A directory that cannot be opened is drawn as if it were empty, which
        // is the one thing the tree must not say about it. Count it, and the
        // entries inside a directory that lists but cannot be entered, so the
        // shape the agent reads is not quietly smaller than the tree.
        let mut entries: Vec<_> = Vec::new();
        match std::fs::read_dir(dir) {
            Ok(read) => {
                for entry in read {
                    match entry {
                        Ok(entry) => entries.push(entry),
                        Err(_) => *unreadable += 1,
                    }
                }
            }
            Err(_) => {
                *unreadable += 1;
                return;
            }
        }
        entries.sort_by_key(|e| {
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            (!is_dir, e.file_name().to_string_lossy().to_lowercase())
        });

        let count = entries.len();
        for (i, entry) in entries.iter().enumerate() {
            if lines.len() >= max_entries {
                lines.push(format!(
                    "{}... (truncated at {} entries)",
                    prefix, max_entries
                ));
                return;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let is_last = i == count - 1;
            let connector = if is_last {
                "\u{2514}\u{2500}\u{2500} "
            } else {
                "\u{251C}\u{2500}\u{2500} "
            };
            let child_prefix = if is_last {
                format!("{}    ", prefix)
            } else {
                format!("{}\u{2502}   ", prefix)
            };

            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => {
                    *unreadable += 1;
                    continue;
                }
            };

            if meta.is_dir() {
                *dir_count += 1;
                lines.push(format!("{}{}{}/", prefix, connector, name));
                build_tree(
                    &entry.path(),
                    &child_prefix,
                    depth + 1,
                    max_depth,
                    show_hidden,
                    name_filter,
                    lines,
                    file_count,
                    dir_count,
                    total_size,
                    unreadable,
                    max_entries,
                );
            } else if meta.is_file() {
                if let Some(ref filter) = name_filter {
                    if !filter.is_match(&name) {
                        continue;
                    }
                }
                *file_count += 1;
                *total_size += meta.len();
                let size_str = if meta.len() < 1024 {
                    format!("{} B", meta.len())
                } else if meta.len() < 1_048_576 {
                    format!("{:.1} KB", meta.len() as f64 / 1024.0)
                } else {
                    format!("{:.1} MB", meta.len() as f64 / 1_048_576.0)
                };
                lines.push(format!("{}{}{} ({})", prefix, connector, name, size_str));
            }
        }
    }

    let mut unreadable: u64 = 0;
    build_tree(
        base_path,
        "",
        0,
        max_depth,
        show_hidden,
        &name_filter,
        &mut tree_lines,
        &mut file_count,
        &mut dir_count,
        &mut total_size,
        &mut unreadable,
        MAX_ENTRIES,
    );

    let total_human = human_bytes(total_size);

    Ok(json!({
        "success": true,
        "tree": tree_lines.join("\n"),
        "stats": {
            "files": file_count,
            "dirs": dir_count,
            "total_size": total_size,
            "total_size_human": total_human,
        },
        "truncated": tree_lines.len() >= MAX_ENTRIES,
        "unreadable": unreadable,
    }))
}

/// CLI `app_info`: version, platform, cwd, `mode: "cli"`. The GUI
/// handler answers a different question (connection state) and needs
/// a Tauri app handle, so it is not a substitute.
pub async fn app_info_cli(_ctx: &dyn ToolCtx, _args: &Value) -> Result<Value, ToolError> {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "?".to_string());
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "working_directory": cwd,
        "mode": "cli",
    }))
}

/// Local file digest. Does not need a GUI app handle.
pub async fn hash_file(ctx: &dyn ToolCtx, args: &Value) -> Result<Value, ToolError> {
    let path = resolve_local_path(&get_str(args, "path")?, ctx.context_local_path());
    validate_path(&path, "path").map_err(map_str_err)?;
    let algorithm = get_str_opt(args, "algorithm").unwrap_or_else(|| "sha256".to_string());
    let p = std::path::Path::new(&path);
    if !p.is_file() {
        return Err(ToolError::Exec(format!("Path is not a file: {path}")));
    }
    let hash = crate::cyber_tools::hash_file(path.clone(), algorithm.clone(), None, None, None)
        .await
        .map_err(map_str_err)?;
    Ok(json!({
        "path": path,
        "algorithm": algorithm,
        "hash": hash,
    }))
}

#[cfg(test)]
mod tests {
    use super::resolve_local_path;

    // resolve_local_path reads the process-global HOME/USERPROFILE env vars and
    // several tests mutate them. cargo runs tests in parallel threads within a
    // single process, so without serialization one test clearing HOME races
    // another that expects it set (surfaced as a flaky tilde-expansion failure).
    // Every env-mutating test takes this lock so they never overlap.

    fn with_home<T>(home: &str, f: impl FnOnce() -> T) -> T {
        let _env = crate::test_env::lock();
        let prev = std::env::var("HOME").ok();
        std::env::set_var("HOME", home);
        let out = f();
        match prev {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        out
    }

    #[test]
    fn absolute_path_returned_unchanged() {
        assert_eq!(
            resolve_local_path("/home/alice", Some("/tmp")),
            "/home/alice"
        );
        assert_eq!(resolve_local_path("/", Some("/tmp")), "/");
    }

    #[test]
    fn relative_path_joined_with_base() {
        assert_eq!(
            resolve_local_path("foo", Some("/home/alice")),
            "/home/alice/foo"
        );
        assert_eq!(
            resolve_local_path("alice/", Some("/home/alice")),
            "/home/alice/alice/"
        );
        // Trailing slash in base must not produce double-slash on join.
        assert_eq!(
            resolve_local_path("foo", Some("/home/alice/")),
            "/home/alice/foo"
        );
    }

    #[test]
    fn relative_path_without_base_returned_unchanged() {
        assert_eq!(resolve_local_path("foo", None), "foo");
        assert_eq!(resolve_local_path("foo", Some("")), "foo");
    }

    #[test]
    fn tilde_expanded_to_home_when_alone() {
        with_home("/home/alice", || {
            assert_eq!(resolve_local_path("~", None), "/home/alice");
            // Base must NOT override tilde expansion: `~` always means $HOME.
            assert_eq!(resolve_local_path("~", Some("/tmp")), "/home/alice");
        });
    }

    #[test]
    fn tilde_slash_expanded_to_home_subpath() {
        with_home("/home/alice", || {
            assert_eq!(
                resolve_local_path("~/Documents", None),
                "/home/alice/Documents"
            );
            assert_eq!(
                resolve_local_path("~/Documents/foo.txt", Some("/tmp")),
                "/home/alice/Documents/foo.txt"
            );
        });
    }

    #[test]
    fn tilde_without_home_falls_back_to_base() {
        // If $HOME is unset and $USERPROFILE is unset, `~` is treated as a
        // regular relative path and joined with base.
        let _env = crate::test_env::lock();
        let prev_home = std::env::var("HOME").ok();
        let prev_userprofile = std::env::var("USERPROFILE").ok();
        std::env::remove_var("HOME");
        std::env::remove_var("USERPROFILE");
        assert_eq!(resolve_local_path("~", Some("/tmp")), "/tmp/~");
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_userprofile {
            Some(v) => std::env::set_var("USERPROFILE", v),
            None => std::env::remove_var("USERPROFILE"),
        }
    }
    /// On Unix a backslash is part of a file name: `.ssh\notes.txt` in a home
    /// that is also a Git worktree sits beside `.ssh` and stays usable, while
    /// a real `.ssh` descendant and a symlink into `.ssh` are still refused.
    /// The home's own name holds a literal backslash, so the protected entries
    /// must keep it too; the policy is built for that home explicitly, leaving
    /// the process-wide `HOME` alone for tests running in parallel.
    #[cfg(unix)]
    #[test]
    fn native_check_keeps_unix_backslashes_literal_beside_a_protected_folder() {
        let root = tempfile::tempdir().expect("root");
        let home_path = root.path().join(r"user\name");
        std::fs::create_dir_all(home_path.join(".ssh")).expect("mkdir .ssh");
        std::fs::write(home_path.join(".ssh").join("id_test"), "key\n").expect("write key");
        std::fs::write(home_path.join(r".ssh\notes.txt"), "notes\n").expect("write sibling");
        std::os::unix::fs::symlink(home_path.join(".ssh"), home_path.join("keys"))
            .expect("symlink");
        let policy = super::PathPolicy::for_home(Some(&home_path.to_string_lossy()));

        policy
            .check_native(&home_path.join(r".ssh\notes.txt"), "path")
            .expect("a literal backslash sibling of .ssh must stay usable");
        let inside = policy
            .check_native(&home_path.join(".ssh").join("id_test"), "path")
            .expect_err("a real .ssh descendant must be refused");
        assert!(inside.contains("sensitive path"), "{inside}");
        let via_link = policy
            .check_native(&home_path.join("keys").join("id_test"), "path")
            .expect_err("a symlink into .ssh must be refused");
        assert!(via_link.contains("sensitive path"), "{via_link}");

        // A separate `user/name` beside the real home `user\name` holds nothing
        // protected, while the home's real ancestor is still refused.
        let home_str = home_path.to_string_lossy().into_owned();
        std::fs::create_dir_all(root.path().join("user").join("name")).expect("mkdir user/name");
        let lookalike = root
            .path()
            .join("user")
            .join("name")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            super::protected_location_below_in(&policy, &lookalike, true),
            None,
            "unrelated user/name must not match protected path under user\\name"
        );
        assert!(
            super::protected_location_below_in(&policy, &root.path().to_string_lossy(), true)
                .is_some(),
            "real ancestor of user\\name/.ssh must still be refused"
        );
        assert!(
            !super::is_dangerous_root_for(Some(&home_str), &lookalike),
            "unrelated user/name must not be treated as dangerous root for home user\\name"
        );
        assert!(
            super::is_dangerous_root_for(Some(&home_str), &home_str),
            "the home user\\name itself must stay dangerous"
        );
        assert!(
            super::is_dangerous_root_for(Some(&home_str), &root.path().to_string_lossy()),
            "an ancestor of home user\\name must stay dangerous"
        );

        // Move guard uses native path remainders too: moving `S` holding
        // `x\y/.ssh` into `D` would create protected `D/x\y/.ssh` (refused),
        // while `S` holding only `x/y/.ssh` would not (allowed).
        let move_root = tempfile::tempdir().expect("move_root");
        let dest_d = move_root.path().join("D");
        std::fs::create_dir_all(&dest_d).expect("mkdir D");
        let move_home = dest_d.join(r"x\y");
        let move_policy = super::PathPolicy::for_home(Some(&move_home.to_string_lossy()));
        let src_real = move_root.path().join("S_real");
        std::fs::create_dir_all(src_real.join(r"x\y").join(".ssh")).expect("mkdir S_real");
        assert!(
            super::carried_into_protected_in(
                &move_policy,
                &src_real.to_string_lossy(),
                &dest_d.to_string_lossy(),
            )
            .is_some(),
            "moving x\\y/.ssh into D must be refused"
        );
        let src_lookalike = move_root.path().join("S_lookalike");
        std::fs::create_dir_all(src_lookalike.join("x").join("y").join(".ssh"))
            .expect("mkdir S_lookalike");
        assert_eq!(
            super::carried_into_protected_in(
                &move_policy,
                &src_lookalike.to_string_lossy(),
                &dest_d.to_string_lossy(),
            ),
            None,
            "moving unrelated x/y/.ssh into D must be allowed"
        );

        // The delete and move guard sees what exists below the home through
        // the native spelling too: `~/.ssh` exists, `~/.config/aeroftp` not.
        let found = super::protected_location_below_in(&policy, &home_str, true)
            .expect("an existing protected location below the home");
        assert!(found.ends_with("/.ssh"), "{found}");
        std::fs::remove_dir_all(home_path.join(".ssh")).expect("remove .ssh");
        assert_eq!(
            super::protected_location_below_in(&policy, &home_str, true),
            None,
            "no protected location exists below the home any more"
        );
        assert!(
            super::protected_location_below_in(&policy, &home_str, false).is_some(),
            "one could still be created"
        );
    }
}

/// SECVAL-A (v4.2.0 pre-release validation, lead 7): the sensitive-path
/// denylist must hold for a write target whose parent directory does not exist
/// yet. Each probe runs against a throwaway HOME. The first test is the control
/// (an existing parent is refused today); the others probe the missing-ancestor
/// branch where both canonicalize calls fail.
#[cfg(test)]
mod secval_a_tests {
    use super::validate_path;
    use std::path::Path;

    fn with_temp_home<T>(f: impl FnOnce(&Path) -> T) -> T {
        let _env = crate::test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let home = std::fs::canonicalize(dir.path())
            .expect("canonical tempdir")
            .join("home");
        std::fs::create_dir_all(&home).expect("create home");
        let prev = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        let out = f(&home);
        match prev {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        out
    }

    fn check(p: &Path) -> Result<(), String> {
        validate_path(p.to_str().expect("utf8 path"), "local_path")
    }

    #[test]
    fn secval_a_control_existing_ssh_parent_is_denied() {
        with_temp_home(|home| {
            std::fs::create_dir_all(home.join(".ssh")).unwrap();
            let r = check(&home.join(".ssh").join("authorized_keys"));
            assert!(r.is_err(), "control: expected a refusal, got {r:?}");
        });
    }

    #[test]
    fn secval_a_missing_intermediate_dir_under_ssh_is_denied() {
        with_temp_home(|home| {
            std::fs::create_dir_all(home.join(".ssh")).unwrap();
            let p = home.join(".ssh").join("nested").join("authorized_keys");
            let r = check(&p);
            assert!(r.is_err(), "fail-open: {} -> {r:?}", p.display());
        });
    }

    #[test]
    fn secval_a_missing_ssh_dir_on_fresh_account_is_denied() {
        with_temp_home(|home| {
            let p = home.join(".ssh").join("authorized_keys");
            let r = check(&p);
            assert!(r.is_err(), "fail-open: {} -> {r:?}", p.display());
        });
    }

    #[test]
    fn secval_a_new_subdir_under_config_aeroftp_is_denied() {
        with_temp_home(|home| {
            std::fs::create_dir_all(home.join(".config").join("aeroftp")).unwrap();
            let p = home
                .join(".config")
                .join("aeroftp")
                .join("plugins")
                .join("x")
                .join("plugin.json");
            let r = check(&p);
            assert!(r.is_err(), "fail-open: {} -> {r:?}", p.display());
        });
    }

    #[cfg(unix)]
    #[test]
    fn secval_a_symlinked_ancestor_with_missing_tail_is_denied() {
        with_temp_home(|home| {
            std::fs::create_dir_all(home.join(".ssh")).unwrap();
            let work = home.join("work");
            std::fs::create_dir_all(&work).unwrap();
            std::os::unix::fs::symlink(home.join(".ssh"), work.join("link")).unwrap();
            let p = work.join("link").join("nested").join("authorized_keys");
            let r = check(&p);
            assert!(
                r.is_err(),
                "fail-open through symlink: {} -> {r:?}",
                p.display()
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn secval_a_dangling_symlink_leaf_into_ssh_is_denied() {
        with_temp_home(|home| {
            std::fs::create_dir_all(home.join(".ssh")).unwrap();
            let work = home.join("work");
            std::fs::create_dir_all(&work).unwrap();
            // The link exists, its target does not: a write through it would
            // create ~/.ssh/authorized_keys.
            let leaf = work.join("notes.txt");
            std::os::unix::fs::symlink(home.join(".ssh").join("authorized_keys"), &leaf).unwrap();
            let r = check(&leaf);
            assert!(
                r.is_err(),
                "fail-open through dangling symlink: {} -> {r:?}",
                leaf.display()
            );
        });
    }

    #[test]
    fn secval_a_ordinary_missing_write_target_is_allowed() {
        // Regression guard for the fix: a new file in a new folder under a
        // non-sensitive part of HOME must stay allowed.
        with_temp_home(|home| {
            let p = home.join("Downloads").join("new").join("file.bin");
            let r = check(&p);
            assert!(r.is_ok(), "false refusal: {} -> {r:?}", p.display());
        });
    }
}

#[cfg(test)]
mod windows_home_denylist_tests {
    use super::*;

    #[test]
    fn everything_absolute_lies_below_the_root() {
        assert!(path_matches_prefix("/etc/sudoers", "/"));
        assert!(path_matches_prefix("/", "/"));
        assert!(path_matches_prefix("/home/u/.ssh/id", "/home/u/.ssh"));
        assert!(!path_matches_prefix("/home/u/.sshx", "/home/u/.ssh"));
        assert!(!path_matches_prefix("/bootcamp", "/boot"));
        assert_eq!(path_below("/home/u/.ssh", "/"), Some("home/u/.ssh"));
        assert_eq!(path_below("c:/users/me/.ssh", "c:"), Some("users/me/.ssh"));
    }

    #[test]
    fn a_canonical_windows_path_matches_the_home_prefix() {
        let home = comparable_path(r"C:\Users\Me", true);
        let target = comparable_path(r"\\?\C:\Users\me\.SSH\id_ed25519", true);
        assert!(
            path_matches_prefix(&target, &format!("{home}/.ssh")),
            "{target}"
        );
        let unc = comparable_path(r"\\?\UNC\server\share\x\", true);
        assert_eq!(unc, "//server/share/x");
        // Case is kept where the filesystem distinguishes it.
        assert_eq!(comparable_path("/home/Me/.SSH/", false), "/home/Me/.SSH");
    }

    #[test]
    fn every_filesystem_root_is_refused_whatever_drive_holds_the_home() {
        for root in [
            r"\\?\E:\",
            r"E:\",
            r"\\?\UNC\server\share\",
            r"\\server\share",
        ] {
            let comparable = comparable_path(root, true);
            assert!(is_filesystem_root(&comparable), "{root} as {comparable}");
        }
        assert!(is_filesystem_root("/"));
        for inside in [
            r"\\?\E:\data",
            r"\\?\UNC\server\share\dir",
            "/home",
            "c:users",
        ] {
            let comparable = comparable_path(inside, true);
            assert!(!is_filesystem_root(&comparable), "{inside} as {comparable}");
        }
    }

    #[test]
    fn the_home_denylist_applies_when_only_userprofile_is_set() {
        let _env = crate::test_env::lock();
        let dir = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(dir.path()).unwrap().join("profile");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let prev_home = std::env::var_os("HOME");
        let prev_profile = std::env::var_os("USERPROFILE");
        std::env::remove_var("HOME");
        std::env::set_var("USERPROFILE", &home);
        let target = home.join(".ssh").join("authorized_keys");
        let result = validate_path(target.to_str().unwrap(), "local_path");
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_profile {
            Some(v) => std::env::set_var("USERPROFILE", v),
            None => std::env::remove_var("USERPROFILE"),
        }
        let err = result.expect_err("~/.ssh must be denied with only USERPROFILE set");
        assert!(err.contains("sensitive path denied"), "{err}");
    }
}
