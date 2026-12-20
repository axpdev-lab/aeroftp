// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Per-scheme URL handler settings and OS default-handler integration.
//!
//! Two independent switches per scheme:
//! - `enabled` is AeroFTP's own gate. When it is off, the app does not accept
//!   links for that scheme, whatever the OS thinks. Toggling it never touches
//!   the OS default handler.
//! - `makeDefault` (only on an explicit apply request) asks the OS to make
//!   AeroFTP the handler: `xdg-mime` on Linux, the Default apps settings page
//!   on Windows, and LaunchServices on macOS.
//!
//! The scheme catalog is the shared installer contract in
//! `src-tauri/installer/url-schemes.json`, a flat JSON array of scheme names.
//! It is parsed and validated on every use; anything outside it fails closed.

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The dispatcher's own routing and target lookup, so the Linux ownership
/// check follows a packaged `/usr/bin/aeroftp` to the GUI it starts with the
/// code the dispatcher runs (see [`exec_launches_this_install`]).
#[cfg(target_os = "linux")]
#[path = "cli_dispatch.rs"]
mod cli_dispatch;

const CATALOG_JSON: &str = include_str!("../installer/url-schemes.json");
const SETTINGS_FILENAME: &str = "url-handlers.json";

/// Serializes settings writes and OS default changes within this process.
static OPERATION_LOCK: Mutex<()> = Mutex::new(());

/// One row of the status array returned to the frontend.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UrlHandlerStatus {
    pub scheme: String,
    pub enabled: bool,
    pub current_handler: Option<String>,
    pub is_default: bool,
    pub managed_by: String,
    pub can_make_default: bool,
}

/// The validated scheme catalog, in catalog order.
pub fn schemes() -> Result<Vec<String>, String> {
    parse_catalog(CATALOG_JSON)
}

fn parse_catalog(text: &str) -> Result<Vec<String>, String> {
    let values: Vec<String> =
        serde_json::from_str(text).map_err(|e| format!("URL scheme catalog is invalid: {e}"))?;
    let mut seen = std::collections::BTreeSet::new();
    for value in &values {
        if !is_valid_scheme_syntax(value) || value.to_ascii_lowercase() != *value {
            return Err(format!("URL scheme catalog entry is invalid: {value:?}"));
        }
        if !seen.insert(value.clone()) {
            return Err(format!("URL scheme catalog repeats scheme: {value:?}"));
        }
    }
    if values.is_empty() {
        return Err("URL scheme catalog is empty".to_string());
    }
    Ok(values)
}

/// Scheme syntax per RFC 3986: a letter, then letters, digits, `+`, `-`, `.`.
fn is_valid_scheme_syntax(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    (1..=64).contains(&scheme.len())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// The catalog scheme `raw` names, lowercased, or `None` when it names none.
fn normalize_scheme(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_ascii_lowercase();
    if !is_valid_scheme_syntax(&lowered) {
        return None;
    }
    let catalog = schemes().ok()?;
    catalog.into_iter().find(|scheme| scheme == &lowered)
}

// ---------------------------------------------------------------------------
// Persistent per-scheme settings
// ---------------------------------------------------------------------------

fn settings_path_in(dir: &Path) -> PathBuf {
    dir.join(SETTINGS_FILENAME)
}

fn load_settings_from(path: &Path) -> Result<BTreeMap<String, bool>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("Cannot read URL handler settings: {e}")),
    };
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("URL handler settings are invalid: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "URL handler settings are invalid: expected a JSON object".to_string())?;
    let catalog = schemes()?;
    let mut settings = BTreeMap::new();
    for (key, entry) in object {
        if !catalog.contains(key) {
            return Err(format!(
                "URL handler settings name an unknown scheme: {key:?}"
            ));
        }
        let enabled = entry
            .as_bool()
            .ok_or_else(|| format!("URL handler setting for {key:?} is not a boolean"))?;
        settings.insert(key.clone(), enabled);
    }
    Ok(settings)
}

fn load_settings() -> Result<BTreeMap<String, bool>, String> {
    let dir = crate::portable::cli_app_config_dir()
        .ok_or_else(|| "Cannot resolve the configuration directory".to_string())?;
    load_settings_from(&settings_path_in(&dir))
}

fn save_settings_to(path: &Path, settings: &BTreeMap<String, bool>) -> Result<(), String> {
    let text = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Cannot serialize URL handler settings: {e}"))?;
    write_atomic(path, text.as_bytes(), true)
}

/// Write `contents` through an unpredictable `NamedTempFile` in the target
/// folder and persist it over `path`, so a reader never sees a half-written
/// file and a failed write keeps the old one.
fn write_atomic(path: &Path, contents: &[u8], private: bool) -> Result<(), String> {
    use std::io::Write;
    let parent = path.parent().ok_or("Settings path has no parent folder")?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| {
        format!(
            "Cannot create a temporary file in {}: {e}",
            parent.display()
        )
    })?;
    temp.write_all(contents)
        .map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if private { 0o600 } else { 0o644 };
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("Cannot set permissions on {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = private;
    }
    temp.persist(path)
        .map_err(|e| format!("Cannot replace {}: {}", path.display(), e.error))?;
    Ok(())
}

/// The stored choice for a normalized scheme: stored value, default enabled.
fn setting_for(settings: &BTreeMap<String, bool>, scheme: &str) -> bool {
    settings.get(scheme).copied().unwrap_or(true)
}

/// Whether AeroFTP accepts links for `scheme`.
///
/// Fails closed: an unknown or malformed scheme, an unreadable or invalid
/// settings file, and an unresolvable configuration directory all answer
/// `false`. A scheme with no stored choice defaults to enabled.
pub fn enabled(scheme: &str) -> bool {
    let Some(normalized) = normalize_scheme(scheme) else {
        return false;
    };
    match load_settings() {
        Ok(settings) => setting_for(&settings, &normalized),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn url_handlers_status(webview: tauri::Webview) -> Result<Vec<UrlHandlerStatus>, String> {
    crate::only_main_window(webview.label(), "url_handlers_status")?;
    tauri::async_runtime::spawn_blocking(status_inner)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn url_handlers_apply(
    webview: tauri::Webview,
    scheme: String,
    enabled: bool,
    make_default: bool,
) -> Result<Vec<UrlHandlerStatus>, String> {
    crate::only_main_window(webview.label(), "url_handlers_apply")?;
    tauri::async_runtime::spawn_blocking(move || apply_inner(&scheme, enabled, make_default))
        .await
        .map_err(|e| e.to_string())?
}

fn status_inner() -> Result<Vec<UrlHandlerStatus>, String> {
    let settings = load_settings()?;
    build_status(&settings)
}

fn apply_inner(
    raw_scheme: &str,
    enabled_flag: bool,
    make_default: bool,
) -> Result<Vec<UrlHandlerStatus>, String> {
    let scheme = normalize_scheme(raw_scheme)
        .ok_or_else(|| format!("Unknown URL scheme: {raw_scheme:?}"))?;
    if make_default && !enabled_flag {
        return Err("Enable this scheme before making AeroFTP its default handler".to_string());
    }
    let _guard = OPERATION_LOCK
        .lock()
        .map_err(|_| "URL handler operation lock is poisoned")?;
    let dir = crate::portable::cli_app_config_dir()
        .ok_or_else(|| "Cannot resolve the configuration directory".to_string())?;
    let path = settings_path_in(&dir);
    let mut settings = load_settings_from(&path)?;
    settings.insert(scheme.clone(), enabled_flag);
    // The AeroFTP-side setting is saved first, so a failed OS step can never
    // leave the OS pointing at a scheme the app refuses to accept.
    save_settings_to(&path, &settings)?;
    if make_default {
        make_default_for_scheme(&scheme)
            .map_err(|e| format!("{e} (the enabled setting for {scheme} was saved)"))?;
    }
    build_status(&settings)
}

fn build_status(settings: &BTreeMap<String, bool>) -> Result<Vec<UrlHandlerStatus>, String> {
    let mut rows = Vec::new();
    for scheme in schemes()? {
        let info = os_info_for_scheme(&scheme);
        rows.push(UrlHandlerStatus {
            enabled: setting_for(settings, &scheme),
            scheme,
            current_handler: info.current_handler,
            is_default: info.is_default,
            managed_by: info.managed_by,
            can_make_default: info.can_make_default,
        });
    }
    Ok(rows)
}

struct OsInfo {
    current_handler: Option<String>,
    is_default: bool,
    managed_by: String,
    can_make_default: bool,
}

// ---------------------------------------------------------------------------
// Linux (xdg-mime; AppImage user integration on explicit request)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
const LINUX_DESKTOP_IDS: &[&str] = &[
    "app.aeroftp.AeroFTP.desktop",
    "com.aeroftp.AeroFTP.desktop",
    "AeroFTP.desktop",
    "aeroftp.desktop",
];

/// The dispatcher the .deb, .rpm and AUR packages install. It starts the GUI
/// that `cli_dispatch::resolve_target` finds next to it
/// (`/usr/lib/aeroftp/aeroftp.bin`), so the packaged entries' `Exec` names
/// this path and not the GUI.
#[cfg(target_os = "linux")]
const SHIPPED_DISPATCHER: &str = "/usr/bin/aeroftp";

/// Prefix of the desktop ids AeroFTP writes for AppImages.
#[cfg(target_os = "linux")]
const APPIMAGE_DESKTOP_ID_PREFIX: &str = "app.aeroftp.AeroFTP.appimage-";

/// The desktop id for one AppImage file: the prefix plus a digest of its
/// path. Each AppImage owns its own entry, so making a second copy the
/// default for one scheme never redirects a scheme the first one handles,
/// and the file never touches an installed AeroFTP entry or a foreign one.
#[cfg(target_os = "linux")]
fn appimage_desktop_id(appimage: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(appimage.as_os_str().as_encoded_bytes());
    format!(
        "{APPIMAGE_DESKTOP_ID_PREFIX}{}.desktop",
        &hex::encode(digest)[..16]
    )
}

#[cfg(target_os = "linux")]
fn linux_application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|h| h.join(".local").join("share"))
        });
    if let Some(home) = data_home {
        dirs.push(home.join("applications"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    for dir in data_dirs.split(':').filter(|s| !s.is_empty()) {
        let dir = PathBuf::from(dir);
        if dir.is_absolute() {
            dirs.push(dir.join("applications"));
        }
    }
    dirs
}

/// The first existing file for `id` in XDG order. Only this file is the
/// effective entry; later files with the same id are shadowed.
#[cfg(target_os = "linux")]
fn effective_desktop_path(id: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(id))
        .find(|path| path.is_file())
}

/// The value of `key` in the main `[Desktop Entry]` group. Keys of a
/// `[Desktop Action ...]` group, of any other group, or in a comment do not
/// count: only the main group says how the launcher starts the app.
#[cfg(target_os = "linux")]
fn desktop_main_value<'a>(content: &'a str, key: &str) -> Option<&'a str> {
    let mut in_main = false;
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main || line.starts_with('#') {
            continue;
        }
        if let Some((name, value)) = line.split_once('=') {
            if name.trim() == key {
                return Some(value.trim());
            }
        }
    }
    None
}

/// True when the main group's `Exec` runs AeroFTP and passes it URLs: the
/// shell-open flag with the `%U` field code, or the URL-handler flag with a
/// URL code. The installed-copy check is
/// [`effective_entry_opens_this_install`]; this form is what the tests read.
#[cfg(all(target_os = "linux", test))]
fn desktop_entry_handles_urls(content: &str) -> bool {
    desktop_entry_handles_urls_for(content, &own_executables())
}

/// The paths this process runs from: the executable and, inside an
/// AppImage, the AppImage file the entry's `Exec` names.
#[cfg(target_os = "linux")]
fn own_executables() -> Vec<String> {
    let mut own = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        own.push(exe.to_string_lossy().into_owned());
    }
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        own.push(appimage.to_string_lossy().into_owned());
    }
    own
}

/// What an `Exec` line must start to open links in this process (see
/// [`exec_launches_this_install`]).
#[cfg(target_os = "linux")]
struct ThisInstall {
    /// The paths this process runs from, as written ([`own_executables`]).
    own: Vec<String>,
    /// The absolute ones among them, resolved with symlinks followed.
    resolved: Vec<PathBuf>,
    /// The `PATH` the desktop launcher looks a bare program name up in.
    search_path: Option<std::ffi::OsString>,
    /// Dispatchers, resolved, that start the GUI `cli_dispatch` finds next
    /// to them rather than being the GUI themselves.
    dispatchers: Vec<PathBuf>,
}

/// `path` with symlinks followed. A package update replaces the binary of a
/// running copy: Linux then reports `current_exe` as `<path> (deleted)`, a
/// file that does not exist, while the update sits at `<path>`. That is the
/// same install (the same path the launchers start), so it is resolved there
/// and the running copy still knows its own entries until it restarts.
#[cfg(target_os = "linux")]
fn resolve_own_executable(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok().or_else(|| {
        let replaced = path.to_str()?.strip_suffix(" (deleted)")?;
        std::fs::canonicalize(replaced).ok()
    })
}

#[cfg(target_os = "linux")]
impl ThisInstall {
    fn new(
        own: Vec<String>,
        search_path: Option<std::ffi::OsString>,
        dispatchers: &[&Path],
    ) -> Self {
        let resolved = own
            .iter()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .filter_map(resolve_own_executable)
            .collect();
        let dispatchers = dispatchers
            .iter()
            .filter_map(|path| std::fs::canonicalize(path).ok())
            .collect();
        Self {
            own,
            resolved,
            search_path,
            dispatchers,
        }
    }

    /// This process, the launcher's `PATH` it inherited, and the packaged
    /// dispatcher.
    fn current() -> Self {
        Self::new(
            own_executables(),
            std::env::var_os("PATH"),
            &[Path::new(SHIPPED_DISPATCHER)],
        )
    }
}

/// The main group's `Exec` starts AeroFTP (see [`desktop_exec_aeroftp_args`])
/// and hands it URLs in a form `open_request::from_argv` accepts.
#[cfg(target_os = "linux")]
fn desktop_entry_handles_urls_for(content: &str, own: &[String]) -> bool {
    desktop_main_exec_args(content).is_some_and(|args| {
        desktop_exec_aeroftp_args(&args, own).is_some_and(|(app_args, file_forwarding)| {
            app_args_take_urls(app_args, file_forwarding)
        })
    })
}

/// True when the main group's `Exec` starts exactly the AppImage at
/// `appimage` (the file [`appimage_desktop_entry`] names, with no wrapper)
/// and hands it URLs. Unlike [`desktop_entry_handles_urls_for`], an
/// `aeroftp` binary or another `AeroFTP*.AppImage` does not count: the entry
/// must launch this copy.
#[cfg(target_os = "linux")]
fn desktop_entry_launches_appimage(content: &str, appimage: &Path) -> bool {
    let Some(appimage) = appimage.to_str() else {
        return false;
    };
    desktop_main_exec_args(content).is_some_and(|args| {
        args.split_first().is_some_and(|(program, rest)| {
            desktop_exec_literal(program).as_deref() == Some(appimage)
                && app_args_take_urls(rest, false)
        })
    })
}

/// The arguments of the main group's `Exec`, decoded in the order the
/// Desktop Entry spec gives: the value is a string type, unescaped first
/// ([`desktop_string_unescape`]), then split by the `Exec` quoting rules
/// ([`desktop_exec_args`]). `None` when there is no `Exec` or the string
/// escapes are invalid, as GLib then rejects the key.
#[cfg(target_os = "linux")]
fn desktop_main_exec_args(content: &str) -> Option<Vec<String>> {
    desktop_main_value(content, "Exec")
        .and_then(desktop_string_unescape)
        .map(|exec| desktop_exec_args(&exec))
}

/// Unescape a Desktop Entry value of the string type: `\s`, `\n`, `\t`,
/// `\r` and `\\`. Any other escape, or a backslash at the end of the value,
/// is invalid and gives `None`, as GLib fails the key on it.
#[cfg(target_os = "linux")]
fn desktop_string_unescape(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match chars.next()? {
            's' => ' ',
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            '\\' => '\\',
            _ => return None,
        });
    }
    Some(out)
}

/// An unquoted `Exec` argument that holds no field code, with each `%%`
/// read back as the literal `%` it stands for. `None` when the argument
/// carries any other `%` sequence, which a launcher would expand.
#[cfg(target_os = "linux")]
fn desktop_exec_literal(arg: &str) -> Option<String> {
    let mut out = String::with_capacity(arg.len());
    let mut chars = arg.chars();
    while let Some(c) = chars.next() {
        if c == '%' && chars.next()? != '%' {
            return None;
        }
        out.push(c);
    }
    Some(out)
}

/// True when the arguments AeroFTP receives are exactly a URL-handler form
/// of `open_request::from_argv`, which honours a handler flag only as the
/// first argument: `--desktop-open` followed by a URL field code and nothing
/// after it (every later argument would be read as a target), or
/// `--url-handler` followed by the single-URL code `%u` (that form takes
/// exactly one URL, so `%U` would fail closed on a multi-link launch).
/// Flatpak's `@@u ... @@` wrapper counts only with `--file-forwarding`,
/// without which flatpak passes the markers through as literal arguments.
#[cfg(target_os = "linux")]
fn app_args_take_urls(app_args: &[String], file_forwarding: bool) -> bool {
    let args: Vec<&str> = app_args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--desktop-open", "%U" | "%u"] | ["--url-handler", "%u"] => true,
        ["--desktop-open", "@@u", "%U" | "%u", "@@"] | ["--url-handler", "@@u", "%u", "@@"] => {
            file_forwarding
        }
        _ => false,
    }
}

/// Split an `Exec` value, already string-unescaped (see
/// [`desktop_main_exec_args`]), into its arguments, honouring the desktop
/// entry quoting rules (double quotes, backslash escapes inside them).
#[cfg(target_os = "linux")]
fn desktop_exec_args(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                in_arg = true;
            }
            '\\' if quoted => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            c if c.is_whitespace() && !quoted => {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            }
            c => {
                current.push(c);
                in_arg = true;
            }
        }
    }
    if in_arg {
        args.push(current);
    }
    args
}

/// The arguments AeroFTP itself receives from an `Exec` command line, and
/// whether Flatpak file forwarding is on, or `None` when the program the
/// line starts is not AeroFTP. The program is the first argument, or the
/// command after an `env [OPTION]... [NAME=VALUE]...` prefix (as snapd
/// writes it); it is AeroFTP when it is the `aeroftp` binary (any
/// directory), an `AeroFTP*.AppImage`, the very file this process runs from
/// (a renamed AppImage), or `flatpak run` of AeroFTP's app id (see
/// [`flatpak_run_aeroftp_args`]).
#[cfg(target_os = "linux")]
fn desktop_exec_aeroftp_args<'a>(
    args: &'a [String],
    own: &[String],
) -> Option<(&'a [String], bool)> {
    let (program, rest) = exec_program(args)?;
    let name = file_name_of(program).to_ascii_lowercase();
    if name == "flatpak" {
        return flatpak_run_aeroftp_args(rest);
    }
    let literal = desktop_exec_literal(program);
    let aeroftp = name == "aeroftp"
        || (name.starts_with("aeroftp") && name.ends_with(".appimage"))
        || own
            .iter()
            .any(|path| Some(path.as_str()) == literal.as_deref());
    aeroftp.then_some((rest, false))
}

/// The program an `Exec` command line starts and the arguments it gets: the
/// first argument, or the command after an `env [OPTION]... [NAME=VALUE]...`
/// prefix (see [`env_command`]). `None` for an empty line or an `env` prefix
/// that is not interpreted.
#[cfg(target_os = "linux")]
fn exec_program(args: &[String]) -> Option<(&String, &[String])> {
    let (first, rest) = args.split_first()?;
    if file_name_of(first) == "env" {
        env_command(rest)?.split_first()
    } else {
        Some((first, rest))
    }
}

/// The command and its arguments after the operands of `env`: the options
/// that take no value or a separate value, then `NAME=VALUE` assignments.
/// Any other option (such as `-S`, which re-splits a string) is not
/// interpreted here and fails closed.
#[cfg(target_os = "linux")]
fn env_command(args: &[String]) -> Option<&[String]> {
    env_split(args).map(|(_, command)| command)
}

/// The operands of `env` (options and assignments) and the command after
/// them, read as [`env_command`] describes.
#[cfg(target_os = "linux")]
fn env_split(args: &[String]) -> Option<(&[String], &[String])> {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "-i" | "--ignore-environment" => index += 1,
            "-u" | "--unset" | "-C" | "--chdir" => index += 2,
            "--" => {
                index += 1;
                break;
            }
            option if option.starts_with("--unset=") || option.starts_with("--chdir=") => {
                index += 1
            }
            option if option.starts_with('-') => return None,
            _ => break,
        }
    }
    while args.get(index).is_some_and(|arg| arg.contains('=')) {
        index += 1;
    }
    let command = args.get(index..).filter(|command| !command.is_empty())?;
    Some((&args[..index], command))
}

/// The `PATH` an `Exec` line looks its program up in: `inherited` (the
/// launcher's), as an `env` prefix leaves it. `-i` and `-u PATH` clear it, a
/// `PATH=` assignment sets it; coreutils applies the options before the
/// assignments, which is also their order on the line. `None` when the line
/// runs with no `PATH`.
#[cfg(target_os = "linux")]
fn exec_search_path(
    args: &[String],
    inherited: Option<&std::ffi::OsStr>,
) -> Option<std::ffi::OsString> {
    let mut path = inherited.map(std::ffi::OsStr::to_os_string);
    let Some((first, rest)) = args.split_first() else {
        return path;
    };
    if file_name_of(first) != "env" {
        return path;
    }
    let (operands, _) = env_split(rest)?;
    let mut operands = operands.iter();
    while let Some(arg) = operands.next() {
        match arg.as_str() {
            "-i" | "--ignore-environment" | "--unset=PATH" => path = None,
            "-u" | "--unset" => {
                if operands.next().is_some_and(|name| name == "PATH") {
                    path = None;
                }
            }
            "-C" | "--chdir" => {
                operands.next();
            }
            other => {
                if let Some(value) = other.strip_prefix("PATH=") {
                    path = Some(value.into());
                }
            }
        }
    }
    path
}

/// The file a launcher runs for an `Exec` program (already a literal, see
/// [`desktop_exec_literal`]): an absolute path as written, or a bare name
/// looked up in `search_path` as GLib and `execvp` do, the first directory
/// that holds an executable file of that name. Fails closed with `None` for
/// a relative path with a slash, no `PATH`, or a relative or empty `PATH`
/// entry reached before a match, which would resolve against a working
/// directory this check does not know.
#[cfg(target_os = "linux")]
fn resolve_exec_program(program: &str, search_path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if program.contains('/') {
        return Path::new(program)
            .is_absolute()
            .then(|| PathBuf::from(program));
    }
    if program.is_empty() {
        return None;
    }
    for dir in std::env::split_paths(search_path?) {
        if !dir.is_absolute() {
            return None;
        }
        let candidate = dir.join(program);
        if std::fs::metadata(&candidate)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        {
            return Some(candidate);
        }
    }
    None
}

/// The arguments `flatpak [GLOBAL-OPTION]... run [OPTION]... APP-ID [ARG]...`
/// passes to AeroFTP, and whether `--file-forwarding` is on. The app id is
/// the first non-option argument after `run` and must be AeroFTP's; a
/// `--command=` other than `aeroftp` runs another program inside the
/// sandbox and does not count. Options in the separate-value form are not
/// interpreted: their value would be read as the app id, which fails closed.
#[cfg(target_os = "linux")]
fn flatpak_run_aeroftp_args(args: &[String]) -> Option<(&[String], bool)> {
    let mut rest = args;
    while let Some((arg, tail)) = rest.split_first() {
        rest = tail;
        if arg == "run" {
            break;
        }
        if !arg.starts_with('-') {
            return None;
        }
    }
    let mut file_forwarding = false;
    while let Some((arg, tail)) = rest.split_first() {
        if !arg.starts_with('-') {
            break;
        }
        rest = tail;
        if arg == "--" {
            break;
        }
        if arg == "--file-forwarding" {
            file_forwarding = true;
        } else if let Some(command) = arg.strip_prefix("--command=") {
            if command != "aeroftp" {
                return None;
            }
        } else if arg == "--command" {
            return None;
        }
    }
    let (app_id, app_args) = rest.split_first()?;
    matches!(
        app_id.as_str(),
        "app.aeroftp.AeroFTP" | "com.aeroftp.AeroFTP"
    )
    .then_some((app_args, file_forwarding))
}

#[cfg(target_os = "linux")]
fn file_name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether the effective entry of an installed desktop id passes URLs to
/// this installed copy: [`desktop_entry_handles_urls_for`] reads it as
/// AeroFTP's, and its `Exec` starts this process
/// ([`exec_launches_this_install`]). An entry that starts another
/// installation hands the links to that installation: the Flatpak's export,
/// which sits at the package's own id, a local entry shadowing the package's
/// id with an AppImage's, a Snap's or another native install's `Exec`.
#[cfg(target_os = "linux")]
fn effective_entry_opens_this_install(id: &str, dirs: &[PathBuf], this: &ThisInstall) -> bool {
    effective_desktop_path(id, dirs)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .is_some_and(|content| {
            desktop_entry_handles_urls_for(&content, &this.own)
                && desktop_main_exec_args(&content)
                    .is_some_and(|args| exec_launches_this_install(&args, this))
        })
}

/// Whether an `Exec` line (split into arguments) starts this process,
/// directly or after an `env` prefix. Its program is one of `this.own` as
/// written, or resolves ([`resolve_exec_program`], a bare name through the
/// `PATH` the line runs with, [`exec_search_path`]) to a file that is this
/// process, or to one of `this.dispatchers` that routes these arguments to
/// the GUI and whose GUI target, found by `cli_dispatch::resolve_target` as
/// the dispatcher itself finds it, is this process. Everything else fails
/// closed, whatever the program's name: a Flatpak (`flatpak run`), a Snap
/// launcher, another AppImage, another native `aeroftp`, or a program that
/// does not resolve. [`desktop_exec_aeroftp_args`] still reads all of these
/// as AeroFTP's, for the checks that must never replace an AeroFTP entry.
#[cfg(target_os = "linux")]
fn exec_launches_this_install(args: &[String], this: &ThisInstall) -> bool {
    use cli_dispatch::DispatchRoute;
    let Some((program, rest)) = exec_program(args) else {
        return false;
    };
    let Some(literal) = desktop_exec_literal(program) else {
        return false;
    };
    if this.own.contains(&literal) {
        return true;
    }
    let search_path = exec_search_path(args, this.search_path.as_deref());
    let Some(program_path) = resolve_exec_program(&literal, search_path.as_deref())
        .and_then(|path| std::fs::canonicalize(path).ok())
    else {
        return false;
    };
    if this.resolved.contains(&program_path) {
        return true;
    }
    if !this.dispatchers.contains(&program_path) {
        return false;
    }
    let argv: Vec<std::ffi::OsString> = std::iter::once(&literal)
        .chain(rest)
        .map(std::ffi::OsString::from)
        .collect();
    cli_dispatch::route_from_argv(&argv) == DispatchRoute::Gui
        && cli_dispatch::resolve_target(&program_path, DispatchRoute::Gui)
            .and_then(|target| std::fs::canonicalize(target).ok())
            .is_some_and(|target| this.resolved.contains(&target))
}

/// Our installed desktop ids whose effective entry passes URLs to this
/// installed copy ([`effective_entry_opens_this_install`]).
#[cfg(target_os = "linux")]
fn verified_linux_desktop_ids(dirs: &[PathBuf], this: &ThisInstall) -> Vec<&'static str> {
    LINUX_DESKTOP_IDS
        .iter()
        .copied()
        .filter(|id| effective_entry_opens_this_install(id, dirs, this))
        .collect()
}

#[cfg(target_os = "linux")]
fn linux_is_sandbox() -> bool {
    ["FLATPAK_ID", "SNAP"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|value| !value.is_empty()))
}

/// The AppImage file this process was started from, if it was. Mirrors the
/// startup probe in `lib.rs`: both runtime variables must be absolute, every
/// path must resolve, and the executable must sit inside `APPDIR`.
#[cfg(target_os = "linux")]
fn running_appimage(
    appimage: Option<&std::ffi::OsStr>,
    appdir: Option<&std::ffi::OsStr>,
    current_exe: &Path,
    resolve: impl Fn(&Path) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let appimage = Path::new(appimage.filter(|value| !value.is_empty())?);
    let appdir = Path::new(appdir.filter(|value| !value.is_empty())?);
    if !appimage.is_absolute() || !appdir.is_absolute() {
        return None;
    }
    let appdir = resolve(appdir)?;
    let current_exe = resolve(current_exe)?;
    let appimage = resolve(appimage)?;
    current_exe.starts_with(&appdir).then_some(appimage)
}

#[cfg(target_os = "linux")]
fn current_appimage() -> Option<PathBuf> {
    let current_exe = std::env::current_exe().ok()?;
    running_appimage(
        std::env::var_os("APPIMAGE").as_deref(),
        std::env::var_os("APPDIR").as_deref(),
        &current_exe,
        |path| std::fs::canonicalize(path).ok(),
    )
}

#[cfg(target_os = "linux")]
fn xdg_mime_query_default(scheme: &str) -> Option<String> {
    let mime = format!("x-scheme-handler/{scheme}");
    let out = crate::hidden_command("xdg-mime")
        .arg("query")
        .arg("default")
        .arg(mime)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let handler = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!handler.is_empty()).then_some(handler)
}

#[cfg(target_os = "linux")]
fn xdg_mime_set_default(desktop_id: &str, scheme: &str) -> Result<(), String> {
    let mime = format!("x-scheme-handler/{scheme}");
    let status = crate::hidden_command("xdg-mime")
        .arg("default")
        .arg(desktop_id)
        .arg(&mime)
        .status()
        .map_err(|e| format!("Cannot run xdg-mime: {e}"))?;
    if !status.success() {
        return Err(format!(
            "xdg-mime did not set the handler for {mime} (exit {:?})",
            status.code()
        ));
    }
    match xdg_mime_query_default(scheme) {
        Some(handler) if handler == desktop_id => Ok(()),
        other => Err(format!(
            "{mime} still resolves to {} instead of {desktop_id}",
            other.as_deref().unwrap_or("no handler")
        )),
    }
}

#[cfg(target_os = "linux")]
fn user_applications_dir() -> Result<PathBuf, String> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|home| home.join(".local").join("share"))
        })
        .ok_or_else(|| "Cannot resolve the user applications directory".to_string())?;
    Ok(data_home.join("applications"))
}

/// Quote one `Exec` argument for a desktop entry. Inside the double quotes the
/// desktop entry spec reserves `\`, `"`, `` ` `` and `$`, and a literal `%`
/// must be doubled so it is not read as a field code. The value is a string
/// type too, unescaped once before the quoting rule: each quoting backslash is
/// written doubled, so a reserved character takes `\\` and a literal
/// backslash four (GLib rejects the whole entry on a single one).
#[cfg(target_os = "linux")]
fn desktop_exec_escape(value: &str) -> Result<String, String> {
    if value.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        return Err("Path contains control characters and cannot be put in a desktop entry".into());
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\\\\\"),
            '"' | '`' | '$' => {
                out.push_str("\\\\");
                out.push(c);
            }
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

#[cfg(target_os = "linux")]
fn appimage_desktop_entry(appimage: &Path, schemes: &[String]) -> Result<String, String> {
    if !appimage.is_absolute() {
        return Err("AppImage path is not absolute".to_string());
    }
    let exec_path = appimage
        .to_str()
        .ok_or_else(|| "AppImage path is not valid UTF-8".to_string())?;
    let mime_type: String = schemes
        .iter()
        .map(|scheme| format!("x-scheme-handler/{scheme};"))
        .collect();
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=AeroFTP\nExec={} --desktop-open %U\nIcon=app.aeroftp.AeroFTP\nTerminal=false\nCategories=Network;FileTransfer;\nMimeType={}\nStartupNotify=true\nStartupWMClass=AeroFTP\n",
        desktop_exec_escape(exec_path)?,
        mime_type
    ))
}

/// Write the entry of one AppImage into `dir` under its own id and return
/// the id. Installed entries and other AppImages keep their own files. A
/// file already at this id is replaced only when it is AeroFTP's entry for
/// this very AppImage ([`desktop_entry_launches_appimage`]); one that
/// launches anything else, another AeroFTP copy included, is kept.
#[cfg(target_os = "linux")]
fn write_appimage_entry(dir: &Path, appimage: &Path, schemes: &[String]) -> Result<String, String> {
    let desktop_id = appimage_desktop_id(appimage);
    let path = dir.join(&desktop_id);
    if path.is_file() {
        let existing = std::fs::read_to_string(&path)
            .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
        let ours = desktop_entry_launches_appimage(&existing, appimage)
            && desktop_main_value(&existing, "Name") == Some("AeroFTP");
        if !ours {
            return Err(format!(
                "Refusing to overwrite the foreign desktop entry {}",
                path.display()
            ));
        }
    }
    let content = appimage_desktop_entry(appimage, schemes)?;
    write_atomic(&path, content.as_bytes(), false)?;
    Ok(desktop_id)
}

#[cfg(target_os = "linux")]
fn refresh_desktop_database(dir: &Path) {
    // Best effort: the database rebuild is a cache refresh, not the
    // registration itself, and the tool may be absent.
    let _ = crate::hidden_command("update-desktop-database")
        .arg(dir)
        .status();
}

/// Make the AppImage at `appimage` the handler of `x-scheme-handler/<scheme>`:
/// write its own entry into `user_dir`, check that this file is the
/// effective one for its id in the XDG search order `dirs` and passes URLs
/// to this AppImage, then assign the id through `set_default(desktop_id,
/// scheme)` (`xdg_mime_set_default` in production).
#[cfg(target_os = "linux")]
fn make_appimage_default(
    appimage: &Path,
    scheme: &str,
    catalog: &[String],
    user_dir: &Path,
    dirs: &[PathBuf],
    set_default: impl FnOnce(&str, &str) -> Result<(), String>,
) -> Result<(), String> {
    let desktop_id = write_appimage_entry(user_dir, appimage, catalog)?;
    let path = user_dir.join(&desktop_id);
    refresh_desktop_database(user_dir);
    let effective = effective_desktop_path(&desktop_id, dirs).ok_or_else(|| {
        format!(
            "The AppImage desktop entry {} was not written",
            path.display()
        )
    })?;
    if effective != path {
        return Err(format!(
            "Another desktop entry shadows {} in the applications search order",
            path.display()
        ));
    }
    let written = std::fs::read_to_string(&path)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if !desktop_entry_launches_appimage(&written, appimage) {
        return Err(format!(
            "The desktop entry {} does not launch {}",
            path.display(),
            appimage.display()
        ));
    }
    set_default(&desktop_id, scheme)
}

/// Whether `handler`, the desktop id the XDG default names for a scheme,
/// opens links in this copy of AeroFTP. A running AppImage counts only its
/// own id ([`appimage_desktop_id`]) whose effective entry launches exactly
/// this file ([`desktop_entry_launches_appimage`], the check registration
/// uses): another AppImage's entry passes URLs to AeroFTP too, but to that
/// copy, so this one still offers Make default. Any other install counts
/// only its verified installed ids: an AppImage's entry opens that AppImage,
/// not this install, which then still offers Make default as well.
#[cfg(target_os = "linux")]
fn handler_opens_this_copy(
    handler: &str,
    appimage: Option<&Path>,
    dirs: &[PathBuf],
    verified: &[&str],
) -> bool {
    match appimage {
        Some(appimage) => {
            handler == appimage_desktop_id(appimage)
                && effective_desktop_path(handler, dirs)
                    .and_then(|path| std::fs::read_to_string(path).ok())
                    .is_some_and(|content| desktop_entry_launches_appimage(&content, appimage))
        }
        None => verified.contains(&handler),
    }
}

#[cfg(target_os = "linux")]
fn os_info_for_scheme(scheme: &str) -> OsInfo {
    linux_os_info(
        xdg_mime_query_default(scheme),
        linux_is_sandbox(),
        current_appimage().as_deref(),
        &linux_application_dirs(),
        &ThisInstall::current(),
    )
}

/// The status of one scheme from what the OS reports: the desktop id the
/// XDG default names (`current_handler`), whether this process runs in a
/// sandbox, the AppImage it runs from, the applications search order, and
/// what launches this process ([`ThisInstall`]).
#[cfg(target_os = "linux")]
fn linux_os_info(
    current_handler: Option<String>,
    sandbox: bool,
    appimage: Option<&Path>,
    dirs: &[PathBuf],
    this: &ThisInstall,
) -> OsInfo {
    let verified = verified_linux_desktop_ids(dirs, this);
    let is_default = current_handler
        .as_deref()
        .is_some_and(|handler| handler_opens_this_copy(handler, appimage, dirs, &verified));
    if sandbox {
        // A sandboxed install cannot change the host default, and its exports
        // are not offered as a make-default target from inside the sandbox.
        OsInfo {
            current_handler,
            is_default: false,
            managed_by: "sandbox".to_string(),
            can_make_default: false,
        }
    } else if appimage.is_some() {
        OsInfo {
            current_handler,
            is_default,
            managed_by: "appimage".to_string(),
            can_make_default: true,
        }
    } else {
        OsInfo {
            current_handler,
            is_default,
            managed_by: "xdg-mime".to_string(),
            can_make_default: !verified.is_empty(),
        }
    }
}

#[cfg(target_os = "linux")]
fn make_default_for_scheme(scheme: &str) -> Result<(), String> {
    if linux_is_sandbox() {
        return Err("This sandboxed install cannot change the host default handler".to_string());
    }
    if let Some(appimage) = current_appimage() {
        return make_appimage_default(
            &appimage,
            scheme,
            &schemes()?,
            &user_applications_dir()?,
            &linux_application_dirs(),
            xdg_mime_set_default,
        );
    }
    make_installed_default(
        scheme,
        &linux_application_dirs(),
        &ThisInstall::current(),
        xdg_mime_set_default,
    )
}

/// Make this installed copy the handler of `x-scheme-handler/<scheme>`: the
/// first of its verified desktop ids in the search order `dirs` for `this`
/// (see [`verified_linux_desktop_ids`]) is assigned through
/// `set_default(desktop_id, scheme)` (`xdg_mime_set_default` in production).
#[cfg(target_os = "linux")]
fn make_installed_default(
    scheme: &str,
    dirs: &[PathBuf],
    this: &ThisInstall,
    set_default: impl FnOnce(&str, &str) -> Result<(), String>,
) -> Result<(), String> {
    let verified = verified_linux_desktop_ids(dirs, this);
    let desktop_id = verified.first().copied().ok_or_else(|| {
        "No installed AeroFTP desktop entry that handles URLs was found; \
         install AeroFTP to make it the default handler"
            .to_string()
    })?;
    set_default(desktop_id, scheme)
}

// ---------------------------------------------------------------------------
// Windows (read-only UserChoice status; Default apps settings on request)
// ---------------------------------------------------------------------------

/// ProgID the installer registers for URL schemes. A raw scheme key such as
/// `Software\Classes\ftp` is never assumed to be ours.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PROG_ID: &str = "AeroFTP.Url";

/// Distinct ProgID a portable build registers on an explicit request.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PORTABLE_PROG_ID: &str = "AeroFTP.Url.Portable";

/// RegisteredApplications value name for the portable candidate. Deliberately
/// distinct from the installed name `AeroFTP Links` used by the NSIS and MSI
/// registration, so neither entry overwrites the other.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PORTABLE_APP_NAME: &str = "AeroFTP Portable";

/// ApplicationDescription for the portable capability key. Microsoft requires
/// this value on a capability key, and the text matches the installed
/// registration generated by `scripts/generate-windows-associations.mjs`.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PORTABLE_APPLICATION_DESCRIPTION: &str =
    "Open remote file transfer links in AeroFTP.";

/// Capability key for the portable candidate. Deliberately distinct from the
/// installed capability key used by NSIS and MSI.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PORTABLE_CAPABILITIES_KEY: &str = r"Software\AeroFTP\PortableUrlCapabilities";

/// Per-user RegisteredApplications key. This is the documented location;
/// there is no `Capabilities` segment between `CurrentVersion` and it.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_REGISTERED_APPLICATIONS_KEY: &str = r"Software\RegisteredApplications";

#[cfg_attr(not(windows), allow(dead_code))]
fn windows_prog_id_is_ours(prog: &str) -> bool {
    prog.eq_ignore_ascii_case(WINDOWS_PROG_ID)
        || prog.eq_ignore_ascii_case(WINDOWS_PORTABLE_PROG_ID)
}

/// Default value of the portable ProgID root key.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_PORTABLE_PROG_DESCRIPTION: &str = "AeroFTP URL Handler";

/// One registry value as the foreign-data checks see it. Only `NotFound`
/// (for the value or its key) is absence; a value of another type or one
/// that cannot be read is `Other`, which no check treats as free to
/// overwrite.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum RegText {
    /// The value or its key does not exist.
    Absent,
    /// A `REG_SZ` value.
    Str(String),
    /// A value of another type, or a read that failed for another reason.
    Other,
}

/// Classify one registry read: `Ok(Some(text))` is a `REG_SZ` value,
/// `Ok(None)` a value of any other type, and only a `NotFound` error is
/// absence (access denied and every other error are `Other`).
#[cfg_attr(not(windows), allow(dead_code))]
fn reg_text_from_read(read: std::io::Result<Option<String>>) -> RegText {
    match read {
        Ok(Some(text)) => RegText::Str(text),
        Ok(None) => RegText::Other,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => RegText::Absent,
        Err(_) => RegText::Other,
    }
}

/// True when a value AeroFTP is about to write holds nothing of anyone
/// else: absent, an empty string, or already `ours` (case-insensitive, as
/// Windows compares ProgIDs and key paths).
#[cfg_attr(not(windows), allow(dead_code))]
fn reg_text_is_free_or(value: &RegText, ours: &str) -> bool {
    match value {
        RegText::Absent => true,
        RegText::Str(text) => text.is_empty() || text.eq_ignore_ascii_case(ours),
        RegText::Other => false,
    }
}

/// What the portable ProgID root (`Software\Classes\AeroFTP.Url.Portable`)
/// holds.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortableRoot {
    /// No key, or a key with no default value and no `URL Protocol` marker
    /// beyond an empty one: nothing to overwrite, and no proof of origin.
    Empty,
    /// AeroFTP's own description as the default value, with the empty `URL
    /// Protocol` marker or none: the root AeroFTP writes.
    Ours,
    /// Anything else, including a value of an unexpected type or one that
    /// could not be read: never overwritten.
    Foreign,
}

/// Classify the portable ProgID root from its default value and its `URL
/// Protocol` value.
#[cfg_attr(not(windows), allow(dead_code))]
fn portable_root_state(default: &RegText, url_protocol: &RegText) -> PortableRoot {
    if !reg_text_is_free_or(url_protocol, "") {
        return PortableRoot::Foreign;
    }
    match default {
        RegText::Absent => PortableRoot::Empty,
        RegText::Str(text) if text.is_empty() => PortableRoot::Empty,
        RegText::Str(text) if text == WINDOWS_PORTABLE_PROG_DESCRIPTION => PortableRoot::Ours,
        _ => PortableRoot::Foreign,
    }
}

/// What the command already registered under the portable ProgID is, next
/// to the exact command of the running executable.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum PortableCommand {
    /// Nothing registered yet.
    Absent,
    /// The exact command of this executable.
    Current,
    /// The command a portable AeroFTP writes, under a root that carries
    /// AeroFTP's own description, for an executable that is confirmed gone
    /// (the folder was moved): stale, ours, and repaired in place.
    Relocated,
    /// Anything else, including the command of another portable copy whose
    /// executable is still there, a command whose executable cannot be
    /// checked, and one under a root without AeroFTP's description: left
    /// alone.
    Foreign,
}

/// Classify the registered portable command. `probe_exe` reports on the
/// executable a stale-looking command names (`std::fs::metadata` in
/// production): only `NotFound` proves it gone, and any other error leaves
/// the command alone. Repair also needs positive proof of origin: the root
/// must be [`PortableRoot::Ours`], since only AeroFTP's writer puts its
/// description there next to the command. The executable's file name is
/// not required to be AeroFTP's, because portable mode is detected by the
/// marker beside the executable, not by its name, so a renamed copy that
/// moved is repaired too.
#[cfg_attr(not(windows), allow(dead_code))]
fn classify_portable_command(
    existing: &RegText,
    expected: &str,
    root: PortableRoot,
    probe_exe: impl Fn(&str) -> std::io::Result<()>,
) -> PortableCommand {
    let existing = match existing {
        RegText::Absent => return PortableCommand::Absent,
        RegText::Str(text) if text.is_empty() => return PortableCommand::Absent,
        RegText::Str(text) => text.as_str(),
        RegText::Other => return PortableCommand::Foreign,
    };
    if existing == expected {
        return PortableCommand::Current;
    }
    if root != PortableRoot::Ours {
        return PortableCommand::Foreign;
    }
    let stale = existing
        .strip_prefix('"')
        .and_then(|rest| rest.split_once('"'))
        .is_some_and(|(exe, args)| {
            args == " --url-handler \"%1\""
                && !exe.is_empty()
                && exe.to_ascii_lowercase().ends_with(".exe")
                // A second portable copy that still runs from its own folder
                // shares the ProgID: its working command is not ours to
                // rewrite. Only a command whose executable is confirmed gone
                // is stale; an access error proves nothing.
                && probe_exe(exe).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        });
    if stale {
        PortableCommand::Relocated
    } else {
        PortableCommand::Foreign
    }
}

/// Read one value of an HKCU key as [`RegText`]. A missing key reads as an
/// absent value; any other failure to open the key reads as `Other`.
#[cfg(windows)]
fn read_hkcu_text(key_path: &str, name: &str) -> RegText {
    use winreg::enums::{RegType, HKEY_CURRENT_USER, KEY_READ};
    use winreg::types::FromRegValue;
    use winreg::RegKey;
    reg_text_from_read(
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(key_path, KEY_READ)
            .and_then(|key| key.get_raw_value(name))
            .map(|raw| {
                (raw.vtype == RegType::REG_SZ)
                    .then(|| String::from_reg_value(&raw).ok())
                    .flatten()
            }),
    )
}

/// The state of the portable ProgID root in the registry.
#[cfg(windows)]
fn windows_portable_root() -> PortableRoot {
    let prog_key = format!(r"Software\Classes\{WINDOWS_PORTABLE_PROG_ID}");
    portable_root_state(
        &read_hkcu_text(&prog_key, ""),
        &read_hkcu_text(&prog_key, "URL Protocol"),
    )
}

/// The registered portable command, classified against `expected` under
/// the current root.
#[cfg(windows)]
fn windows_portable_command(expected: &str, root: PortableRoot) -> PortableCommand {
    classify_portable_command(
        &read_hkcu_text(
            &format!(r"Software\Classes\{WINDOWS_PORTABLE_PROG_ID}\shell\open\command"),
            "",
        ),
        expected,
        root,
        |exe| std::fs::metadata(exe).map(|_| ()),
    )
}

/// The package full name of an executable installed from an MSIX package:
/// the folder right under `WindowsApps` in its path.
#[cfg_attr(not(windows), allow(dead_code))]
fn package_full_name_from_exe(exe: &str) -> Option<&str> {
    let mut parts = exe.split(['\\', '/']);
    parts.find(|part| part.eq_ignore_ascii_case("WindowsApps"))?;
    parts.next().filter(|name| !name.is_empty())
}

/// The package family name of a package full name
/// (`Name_Version_Arch_ResourceId_PublisherId` gives `Name_PublisherId`).
#[cfg_attr(not(windows), allow(dead_code))]
fn package_family_name(full_name: &str) -> Option<String> {
    let parts: Vec<&str> = full_name.split('_').collect();
    (parts.len() == 5 && !parts[0].is_empty() && !parts[4].is_empty())
        .then(|| format!("{}_{}", parts[0], parts[4]))
}

/// Whether an application user model id (`Family!AppId`, the value MSIX
/// writes under its generated ProgID) belongs to the package family.
#[cfg_attr(not(windows), allow(dead_code))]
fn aumid_in_family(aumid: &str, family: &str) -> bool {
    aumid
        .split_once('!')
        .is_some_and(|(owner, app)| owner.eq_ignore_ascii_case(family) && !app.is_empty())
}

/// Whether a UserChoice ProgID opens links in this build. A classic build
/// (`packaged` false) recognizes its own ProgIDs
/// ([`windows_prog_id_is_ours`]). A packaged (MSIX) build recognizes only the
/// ProgID MSIX generated for its package family `msix_family`, by the
/// `Application\AppUserModelID` that `read_aumid` returns for it: the
/// classic `AeroFTP.Url` launches the classic executable, not the package,
/// and a packaged build whose family cannot be read recognizes nothing. A
/// ProgID with a path separator would name another key and is not read.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_choice_is_ours(
    prog: &str,
    packaged: bool,
    msix_family: Option<&str>,
    read_aumid: impl FnOnce(&str) -> Option<String>,
) -> bool {
    // A classic ProgID launches the classic executable: this build's only
    // when it is not packaged, whatever its key says.
    let classic = windows_prog_id_is_ours(prog);
    if !packaged || classic {
        return !packaged && classic;
    }
    let Some(family) = msix_family else {
        return false;
    };
    if prog.is_empty() || prog.contains(['\\', '/']) {
        return false;
    }
    read_aumid(prog).is_some_and(|aumid| aumid_in_family(&aumid, family))
}

/// Whether the UserChoice ProgID `prog` opens links in this build. The
/// portable ProgID launches the portable copy that registered it, so it is
/// the default only for a `portable` build whose registered command is
/// exactly its own (`portable_command_is_current`, read only then): an
/// installed or packaged build never counts it, whether that copy still
/// runs or its executable is gone. The other AeroFTP ProgIDs launch an
/// installed copy (`AeroFTP.Url`) or the package (its MSIX ProgID), each
/// counted only by that build ([`windows_choice_is_ours`], told apart by
/// `packaged`), never by a portable one.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_choice_is_default(
    prog: &str,
    portable: bool,
    portable_command_is_current: impl FnOnce() -> bool,
    packaged: bool,
    msix_family: Option<&str>,
    read_aumid: impl FnOnce(&str) -> Option<String>,
) -> bool {
    if prog.eq_ignore_ascii_case(WINDOWS_PORTABLE_PROG_ID) {
        return portable && portable_command_is_current();
    }
    !portable && windows_choice_is_ours(prog, packaged, msix_family, read_aumid)
}

/// The package family of the running executable when it is MSIX-packaged.
#[cfg(windows)]
fn windows_msix_family() -> Option<String> {
    if !crate::windows_packaging::is_packaged() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    package_family_name(package_full_name_from_exe(exe.to_str()?)?)
}

/// The `Application\AppUserModelID` registered for a ProgID, if any.
#[cfg(windows)]
fn windows_prog_aumid(prog: &str) -> Option<String> {
    use winreg::enums::{HKEY_CLASSES_ROOT, KEY_READ};
    use winreg::RegKey;
    RegKey::predef(HKEY_CLASSES_ROOT)
        .open_subkey_with_flags(format!(r"{prog}\Application"), KEY_READ)
        .and_then(|key| key.get_value::<String, _>("AppUserModelID"))
        .ok()
}

/// The command this portable executable registers.
#[cfg(windows)]
fn windows_portable_expected_command() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe
        .to_str()
        .ok_or_else(|| "Executable path is not valid UTF-8".to_string())?;
    if exe.contains('"') {
        return Err("Executable path contains a quote character".to_string());
    }
    Ok(format!("\"{exe}\" --url-handler \"%1\""))
}

/// HKCU key holding the user's explicit protocol choice. URL schemes live
/// under `Shell\Associations\UrlAssociations`; the `Explorer\FileExts` tree is
/// for file extensions only.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_userchoice_key(scheme: &str) -> String {
    format!(r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\{scheme}\UserChoice")
}

#[cfg(windows)]
fn windows_userchoice_prog_id(scheme: &str) -> Option<String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = hkcu
        .open_subkey_with_flags(windows_userchoice_key(scheme), KEY_READ)
        .ok()?;
    let prog = key.get_value::<String, _>("ProgId").ok()?;
    (!prog.is_empty()).then_some(prog)
}

/// The executable file name of a `shell\open\command` value, quoted or bare:
/// `"C:\Program Files\WinSCP\WinSCP.exe" "%1"` names `WinSCP.exe`.
#[cfg_attr(not(windows), allow(dead_code))]
fn command_executable_name(command: &str) -> Option<String> {
    let command = command.trim_start();
    let program = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        None => command.split_whitespace().next()?,
    };
    let name = program.rsplit(['\\', '/']).next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The handler Windows falls back to when the user never picked one: the
/// scheme's merged `HKCR\<scheme>\shell\open\command`, as its program name.
#[cfg(windows)]
fn windows_class_handler(scheme: &str) -> Option<String> {
    use winreg::enums::{HKEY_CLASSES_ROOT, KEY_READ};
    use winreg::RegKey;
    let key = RegKey::predef(HKEY_CLASSES_ROOT)
        .open_subkey_with_flags(format!(r"{scheme}\shell\open\command"), KEY_READ)
        .ok()?;
    let command: String = key.get_value("").ok()?;
    command_executable_name(&command)
}

#[cfg(windows)]
fn os_info_for_scheme(scheme: &str) -> OsInfo {
    let packaged = crate::windows_packaging::is_packaged();
    let portable = crate::portable::is_portable();
    // The user's protected choice wins; without one, Windows opens the
    // scheme's class command, so the status names that program instead of
    // reporting no handler. Only the UserChoice can make AeroFTP the default.
    let user_choice = windows_userchoice_prog_id(scheme);
    let is_default = user_choice.as_deref().is_some_and(|prog| {
        windows_choice_is_default(
            prog,
            // The build that registers the portable candidate, as in
            // `make_default_for_scheme`.
            portable && !packaged,
            // A portable folder that moved leaves the choice on a command
            // for the old executable: not the default until "Make default"
            // repairs the registration.
            || {
                windows_portable_expected_command().is_ok_and(|expected| {
                    windows_portable_command(&expected, windows_portable_root())
                        == PortableCommand::Current
                })
            },
            packaged,
            windows_msix_family().as_deref(),
            windows_prog_aumid,
        )
    });
    let current_handler = user_choice.or_else(|| windows_class_handler(scheme));
    OsInfo {
        current_handler,
        is_default,
        managed_by: if packaged {
            "msix".to_string()
        } else if portable {
            "portable".to_string()
        } else {
            "windows-settings".to_string()
        },
        // Installed and packaged builds register AeroFTP.Url with the
        // installer or manifest; a portable build registers its distinct
        // candidate only on this explicit request. Either way the user
        // confirms the default in Windows Settings.
        can_make_default: true,
    }
}

/// Register the per-user URL candidate for a portable build. This only makes
/// the portable AeroFTP a candidate in Default apps; the user's choice stays
/// protected in the URL UserChoice key and is never written here. Foreign
/// registry data at every key this writes is declined before anything is
/// written. The portable registration uses its own RegisteredApplications
/// value name and capability key, distinct from the installed NSIS and MSI
/// entries, so this never touches those.
#[cfg(windows)]
fn register_portable_candidate() -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    // The exact command this executable registers. An existing command is
    // ours when it is this one, or the same command for an executable the
    // user moved under a root AeroFTP wrote (repaired in place); anything
    // else is foreign and kept.
    let expected_command = windows_portable_expected_command()?;
    let catalog = schemes()?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let prog_key = format!(r"Software\Classes\{WINDOWS_PORTABLE_PROG_ID}");
    // Decline foreign data before writing: a portable ProgID root or command
    // AeroFTP did not write, a RegisteredApplications entry for AeroFTP
    // Portable pointing elsewhere, a foreign ApplicationName or
    // ApplicationDescription at the portable capability key, or a
    // URLAssociations value for a catalog scheme naming a ProgID that is not
    // the portable ProgID. A value of an unexpected type, or one that cannot
    // be read, counts as foreign at every one of these.
    let root = windows_portable_root();
    if root == PortableRoot::Foreign
        || windows_portable_command(&expected_command, root) == PortableCommand::Foreign
    {
        return Err(format!(
            "Refusing to overwrite the foreign {WINDOWS_PORTABLE_PROG_ID} registration"
        ));
    }
    if !reg_text_is_free_or(
        &read_hkcu_text(
            WINDOWS_REGISTERED_APPLICATIONS_KEY,
            WINDOWS_PORTABLE_APP_NAME,
        ),
        WINDOWS_PORTABLE_CAPABILITIES_KEY,
    ) {
        return Err(
            "Refusing to overwrite a foreign AeroFTP Portable RegisteredApplications entry"
                .to_string(),
        );
    }
    if !reg_text_is_free_or(
        &read_hkcu_text(WINDOWS_PORTABLE_CAPABILITIES_KEY, "ApplicationName"),
        WINDOWS_PORTABLE_APP_NAME,
    ) {
        return Err(format!(
            "Refusing to overwrite the foreign ApplicationName at {WINDOWS_PORTABLE_CAPABILITIES_KEY}"
        ));
    }
    if !reg_text_is_free_or(
        &read_hkcu_text(WINDOWS_PORTABLE_CAPABILITIES_KEY, "ApplicationDescription"),
        WINDOWS_PORTABLE_APPLICATION_DESCRIPTION,
    ) {
        return Err(format!(
            "Refusing to overwrite the foreign ApplicationDescription at {WINDOWS_PORTABLE_CAPABILITIES_KEY}"
        ));
    }
    let url_associations = format!(r"{WINDOWS_PORTABLE_CAPABILITIES_KEY}\URLAssociations");
    for scheme in &catalog {
        if !reg_text_is_free_or(
            &read_hkcu_text(&url_associations, scheme),
            WINDOWS_PORTABLE_PROG_ID,
        ) {
            return Err(format!(
                "Refusing to overwrite the foreign URL handler for {scheme}"
            ));
        }
    }
    let (classes, _) = hkcu.create_subkey(&prog_key).map_err(|e| e.to_string())?;
    classes
        .set_value("", &WINDOWS_PORTABLE_PROG_DESCRIPTION)
        .map_err(|e| e.to_string())?;
    classes
        .set_value("URL Protocol", &"")
        .map_err(|e| e.to_string())?;
    let (command, _) = classes
        .create_subkey(r"shell\open\command")
        .map_err(|e| e.to_string())?;
    command
        .set_value("", &expected_command)
        .map_err(|e| e.to_string())?;
    let (capabilities, _) = hkcu
        .create_subkey(WINDOWS_PORTABLE_CAPABILITIES_KEY)
        .map_err(|e| e.to_string())?;
    capabilities
        .set_value("ApplicationName", &WINDOWS_PORTABLE_APP_NAME)
        .map_err(|e| e.to_string())?;
    capabilities
        .set_value(
            "ApplicationDescription",
            &WINDOWS_PORTABLE_APPLICATION_DESCRIPTION,
        )
        .map_err(|e| e.to_string())?;
    let (url_assoc, _) = hkcu
        .create_subkey(&url_associations)
        .map_err(|e| e.to_string())?;
    for scheme in &catalog {
        url_assoc
            .set_value(scheme, &WINDOWS_PORTABLE_PROG_ID)
            .map_err(|e| e.to_string())?;
    }
    let (reg_apps, _) = hkcu
        .create_subkey(WINDOWS_REGISTERED_APPLICATIONS_KEY)
        .map_err(|e| e.to_string())?;
    reg_apps
        .set_value(
            WINDOWS_PORTABLE_APP_NAME,
            &WINDOWS_PORTABLE_CAPABILITIES_KEY,
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(windows)]
fn make_default_for_scheme(_scheme: &str) -> Result<(), String> {
    if !crate::windows_packaging::is_packaged() && crate::portable::is_portable() {
        register_portable_candidate()?;
    }
    // Windows protects the default. Open Default apps and let the user pick;
    // the returned status re-reads the registry, so it never claims a default
    // the user has not confirmed.
    crate::hidden_command("explorer.exe")
        .arg("ms-settings:defaultapps")
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Cannot open Windows Default apps settings: {e}"))
}

// ---------------------------------------------------------------------------
// macOS (LaunchServices, no new dependencies)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos_ls {
    use std::ffi::{c_char, c_void, CString};

    const ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            cstr: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFRelease(value: *const c_void);
        fn CFStringGetMaximumSizeForEncoding(value: *const c_void, encoding: u32) -> isize;
        fn CFStringGetCString(
            value: *const c_void,
            buffer: *mut u8,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFBundleGetMainBundle() -> *const c_void;
        fn CFBundleGetIdentifier(bundle: *const c_void) -> *const c_void;
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn LSCopyDefaultHandlerForURLScheme(scheme: *const c_void) -> *const c_void;
        fn LSSetDefaultHandlerForURLScheme(scheme: *const c_void, bundle_id: *const c_void) -> i32;
    }

    /// An owned CFString, released on drop.
    struct CfString(*const c_void);

    impl Drop for CfString {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: self.0 came from CFStringCreateWithCString, which
                // returns a +1 reference this wrapper owns.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_string(value: &str) -> Option<CfString> {
        let cstr = CString::new(value).ok()?;
        // SAFETY: cstr is a live, NUL-terminated string for this call, the
        // allocator argument null means the default allocator, and the result
        // is adopted by CfString.
        let created =
            unsafe { CFStringCreateWithCString(std::ptr::null(), cstr.as_ptr(), ENCODING_UTF8) };
        (!created.is_null()).then_some(CfString(created))
    }

    fn cf_string_to_string(value: *const c_void) -> Option<String> {
        if value.is_null() {
            return None;
        }
        // SAFETY: value is a live CFString for this call; the buffer is sized
        // by CFStringGetMaximumSizeForEncoding plus the terminator.
        unsafe {
            let max = CFStringGetMaximumSizeForEncoding(value, ENCODING_UTF8);
            if max < 0 {
                return None;
            }
            let mut buffer = vec![0u8; max as usize + 1];
            if CFStringGetCString(
                value,
                buffer.as_mut_ptr(),
                buffer.len() as isize,
                ENCODING_UTF8,
            ) == 0
            {
                return None;
            }
            let end = buffer
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(buffer.len());
            String::from_utf8(buffer[..end].to_vec()).ok()
        }
    }

    pub fn own_bundle_id() -> Option<String> {
        // SAFETY: CFBundleGetMainBundle follows the documented contract and
        // returns a borrowed +0 reference; a null bundle has no identifier.
        let bundle = unsafe { CFBundleGetMainBundle() };
        if bundle.is_null() {
            return None;
        }
        // SAFETY: bundle is a live main bundle for this call; the identifier
        // is a borrowed +0 reference and is copied out before it can move.
        let identifier = unsafe { CFBundleGetIdentifier(bundle) };
        cf_string_to_string(identifier)
            .filter(|id| !id.is_empty())
            .or_else(|| Some(crate::portable::APP_IDENTIFIER.to_string()))
    }

    pub fn default_handler_for_scheme(scheme: &str) -> Option<String> {
        let scheme_cf = cf_string(scheme)?;
        // SAFETY: scheme_cf is alive for the call; the result follows the
        // Copy rule, so a non-null return is a +1 reference we own.
        let out = unsafe { LSCopyDefaultHandlerForURLScheme(scheme_cf.0) };
        if out.is_null() {
            return None;
        }
        let handler = cf_string_to_string(out);
        // SAFETY: out is the +1 copy the LaunchServices call returned.
        unsafe { CFRelease(out) };
        handler
    }

    pub fn set_default_handler_for_scheme(scheme: &str, bundle_id: &str) -> Result<(), String> {
        let scheme_cf = cf_string(scheme)
            .ok_or_else(|| "Cannot build the scheme name for LaunchServices".to_string())?;
        let bundle_cf = cf_string(bundle_id)
            .ok_or_else(|| "Cannot build the bundle identifier for LaunchServices".to_string())?;
        // SAFETY: both CFStrings are alive for the call and come from
        // validated inputs (catalog scheme, own bundle identifier).
        let status = unsafe { LSSetDefaultHandlerForURLScheme(scheme_cf.0, bundle_cf.0) };
        if status == 0 {
            Ok(())
        } else {
            Err(format!(
                "LaunchServices refused the default handler change (OSStatus {status})"
            ))
        }
    }
}

#[cfg(target_os = "macos")]
fn os_info_for_scheme(scheme: &str) -> OsInfo {
    let own = macos_ls::own_bundle_id();
    let current_handler = macos_ls::default_handler_for_scheme(scheme);
    let is_default = own.is_some() && own == current_handler;
    OsInfo {
        current_handler,
        is_default,
        managed_by: "launch-services".to_string(),
        can_make_default: own.is_some(),
    }
}

#[cfg(target_os = "macos")]
fn make_default_for_scheme(scheme: &str) -> Result<(), String> {
    let own = macos_ls::own_bundle_id()
        .ok_or_else(|| "Cannot read this app bundle identifier".to_string())?;
    macos_ls::set_default_handler_for_scheme(scheme, &own)?;
    match macos_ls::default_handler_for_scheme(scheme) {
        Some(handler) if handler == own => Ok(()),
        _ => Err(format!(
            "macOS did not confirm AeroFTP as the handler for {scheme}"
        )),
    }
}

// ---------------------------------------------------------------------------
// Other platforms
// ---------------------------------------------------------------------------

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn os_info_for_scheme(_scheme: &str) -> OsInfo {
    OsInfo {
        current_handler: None,
        is_default: false,
        managed_by: "unsupported".to_string(),
        can_make_default: false,
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn make_default_for_scheme(_scheme: &str) -> Result<(), String> {
    Err("This platform cannot set a default URL handler from the app".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_matches_the_shared_contract() {
        assert_eq!(
            schemes().unwrap(),
            ["ftp", "ftps", "ftpes", "sftp", "scp", "webdav", "webdavs", "dav", "davs", "s3"]
        );
    }

    #[test]
    fn catalog_validation_rejects_bad_entries() {
        for bad in [
            "[]",
            "[\"ftp\",\"ftp\"]",
            "[\"FTP\"]",
            "[\"ft p\"]",
            "[\"1ftp\"]",
            "[\"ftp;rm\"]",
            "\"ftp\"",
            "not json",
        ] {
            assert!(parse_catalog(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn scheme_syntax_and_normalization_fail_closed() {
        assert!(is_valid_scheme_syntax("s3"));
        assert!(is_valid_scheme_syntax("a+b-c.d"));
        for bad in ["", "1ftp", "ft p", "ftp/x", "ftp;rm", "ftp\n", "-ftp"] {
            assert!(!is_valid_scheme_syntax(bad), "{bad:?}");
        }
        assert_eq!(normalize_scheme("FTP").as_deref(), Some("ftp"));
        assert_eq!(normalize_scheme(" Sftp ").as_deref(), Some("sftp"));
        for bad in ["gopher", "ftp;rm -rf", "../ftp", "", "ft p"] {
            assert_eq!(normalize_scheme(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn invalid_schemes_are_never_enabled() {
        for bad in ["", "gopher", "ftp;rm", "..//ftp", "not a scheme"] {
            assert!(!enabled(bad), "{bad:?}");
        }
    }

    #[test]
    fn settings_default_enabled_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path_in(dir.path());
        let loaded = load_settings_from(&path).unwrap();
        assert!(loaded.is_empty());
        assert!(
            setting_for(&loaded, "ftp"),
            "missing choice defaults to enabled"
        );
        let mut settings = BTreeMap::new();
        settings.insert("ftp".to_string(), false);
        settings.insert("s3".to_string(), true);
        save_settings_to(&path, &settings).unwrap();
        let reloaded = load_settings_from(&path).unwrap();
        assert!(!setting_for(&reloaded, "ftp"));
        assert!(setting_for(&reloaded, "s3"));
        assert!(
            setting_for(&reloaded, "dav"),
            "unstored scheme stays enabled"
        );
    }

    #[test]
    fn unreadable_or_invalid_settings_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path_in(dir.path());
        for bad in [
            "not json",
            "[\"ftp\"]",
            "{\"ftp\":\"yes\"}",
            "{\"gopher\":false}",
            "{\"FTP\":false}",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(load_settings_from(&path).is_err(), "{bad}");
        }
    }

    #[test]
    fn status_rows_serialize_with_the_contract_keys() {
        let row = UrlHandlerStatus {
            scheme: "ftp".to_string(),
            enabled: false,
            current_handler: Some("other.desktop".to_string()),
            is_default: false,
            managed_by: "xdg-mime".to_string(),
            can_make_default: true,
        };
        let value = serde_json::to_value(&row).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "scheme": "ftp",
                "enabled": false,
                "currentHandler": "other.desktop",
                "isDefault": false,
                "managedBy": "xdg-mime",
                "canMakeDefault": true
            })
        );
        let null_row = UrlHandlerStatus {
            current_handler: None,
            ..row
        };
        assert_eq!(
            serde_json::to_value(&null_row).unwrap()["currentHandler"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn windows_only_the_registered_progids_are_ours() {
        assert_eq!(WINDOWS_PROG_ID, "AeroFTP.Url");
        assert_eq!(WINDOWS_PORTABLE_PROG_ID, "AeroFTP.Url.Portable");
        assert_ne!(WINDOWS_PORTABLE_PROG_ID, WINDOWS_PROG_ID);
        assert_eq!(WINDOWS_PORTABLE_APP_NAME, "AeroFTP Portable");
        assert_eq!(
            WINDOWS_PORTABLE_APPLICATION_DESCRIPTION,
            "Open remote file transfer links in AeroFTP."
        );
        assert!(windows_prog_id_is_ours("AeroFTP.Url"));
        assert!(windows_prog_id_is_ours("aeroftp.url.portable"));
        // A raw scheme key is never ours, and neither is a per-scheme guess.
        for foreign in [
            "ftp",
            "s3",
            "AeroFTP.Url.ftp",
            "AeroFTP.ftp",
            "OtherApp.Url",
        ] {
            assert!(!windows_prog_id_is_ours(foreign), "{foreign}");
        }
    }

    #[test]
    fn a_class_command_names_its_program() {
        assert_eq!(
            command_executable_name(r#""C:\Program Files\WinSCP\WinSCP.exe" "%1""#).as_deref(),
            Some("WinSCP.exe")
        );
        assert_eq!(
            command_executable_name(r"C:\Tools\putty.exe -load %1").as_deref(),
            Some("putty.exe")
        );
        assert_eq!(command_executable_name("   "), None);
        assert_eq!(command_executable_name("\"\" %1"), None);
    }

    fn text(value: &str) -> RegText {
        RegText::Str(value.to_string())
    }

    fn io_error(kind: std::io::ErrorKind) -> std::io::Error {
        std::io::Error::from(kind)
    }

    #[test]
    fn a_moved_portable_registration_is_repaired_only_with_proof_of_origin() {
        let expected = r#""D:\Tools\AeroFTP\AeroFTP.exe" --url-handler "%1""#;
        let moved = text(r#""E:\USB\AeroFTP\AeroFTP.exe" --url-handler "%1""#);
        let gone = |_: &str| Err(io_error(std::io::ErrorKind::NotFound));
        let ours = PortableRoot::Ours;
        assert_eq!(
            classify_portable_command(&RegText::Absent, expected, ours, gone),
            PortableCommand::Absent
        );
        assert_eq!(
            classify_portable_command(&text(""), expected, PortableRoot::Empty, gone),
            PortableCommand::Absent
        );
        assert_eq!(
            classify_portable_command(&text(expected), expected, ours, gone),
            PortableCommand::Current
        );
        // A moved AeroFTP portable: AeroFTP's root, its command shape, and an
        // executable the file system reports as not found.
        assert_eq!(
            classify_portable_command(&moved, expected, ours, gone),
            PortableCommand::Relocated
        );
        // A renamed executable that moved is repaired too: the proof is the
        // root AeroFTP wrote, not the file name.
        assert_eq!(
            classify_portable_command(
                &text(r#""E:\USB\ftp-client.exe" --url-handler "%1""#),
                expected,
                ours,
                gone
            ),
            PortableCommand::Relocated
        );
        // The same well-formed command for an absent other.exe under a root
        // with no identification (or a foreign one) is not repaired.
        let other = text(r#""C:\Other\other.exe" --url-handler "%1""#);
        for root in [PortableRoot::Empty, PortableRoot::Foreign] {
            assert_eq!(
                classify_portable_command(&other, expected, root, gone),
                PortableCommand::Foreign,
                "{root:?}"
            );
            assert_eq!(
                classify_portable_command(&moved, expected, root, gone),
                PortableCommand::Foreign,
                "{root:?}"
            );
        }
        // An access error is not absence: the executable may be there.
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::Other,
        ] {
            assert_eq!(
                classify_portable_command(&moved, expected, ours, |_: &str| Err(io_error(kind))),
                PortableCommand::Foreign,
                "{kind:?}"
            );
        }
        // A second portable copy that still runs keeps its registration:
        // the same command shape, but its executable is on disk.
        assert_eq!(
            classify_portable_command(&moved, expected, ours, |_: &str| Ok(())),
            PortableCommand::Foreign
        );
        for foreign in [
            r#""C:\Other\other.exe" "%1""#,
            r#"C:\Other\other.exe --url-handler "%1""#,
            r#""C:\Other\other.exe" --url-handler "%1" --evil"#,
            r#""C:\Other\run.bat" --url-handler "%1""#,
        ] {
            assert_eq!(
                classify_portable_command(&text(foreign), expected, ours, gone),
                PortableCommand::Foreign,
                "{foreign}"
            );
        }
        // A command value of another type is never read as absent.
        assert_eq!(
            classify_portable_command(&RegText::Other, expected, ours, gone),
            PortableCommand::Foreign
        );
    }

    #[test]
    fn registry_reads_separate_absence_from_foreign_types_and_errors() {
        assert_eq!(reg_text_from_read(Ok(Some("x".into()))), text("x"));
        // A REG_DWORD (any non-REG_SZ value) and a read error are not absent.
        assert_eq!(reg_text_from_read(Ok(None)), RegText::Other);
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::InvalidData,
            std::io::ErrorKind::Other,
        ] {
            assert_eq!(reg_text_from_read(Err(io_error(kind))), RegText::Other);
        }
        assert_eq!(
            reg_text_from_read(Err(io_error(std::io::ErrorKind::NotFound))),
            RegText::Absent
        );

        let dword = reg_text_from_read(Ok(None));
        let denied = reg_text_from_read(Err(io_error(std::io::ErrorKind::PermissionDenied)));
        let absent = reg_text_from_read(Err(io_error(std::io::ErrorKind::NotFound)));
        // A typed foreign root (URL Protocol or default as REG_DWORD) and a
        // root that cannot be read are refused.
        for (default, url_protocol) in [
            (&absent, &dword),
            (&dword, &absent),
            (&text(WINDOWS_PORTABLE_PROG_DESCRIPTION), &dword),
            (&absent, &denied),
            (&denied, &text("")),
        ] {
            assert_eq!(
                portable_root_state(default, url_protocol),
                PortableRoot::Foreign,
                "{default:?} {url_protocol:?}"
            );
        }
        assert_eq!(
            portable_root_state(&text("Someone else"), &absent),
            PortableRoot::Foreign
        );
        assert_eq!(
            portable_root_state(&absent, &text("x")),
            PortableRoot::Foreign
        );
        // A fresh registration (everything absent) is accepted, as is the
        // root AeroFTP writes.
        assert_eq!(portable_root_state(&absent, &absent), PortableRoot::Empty);
        assert_eq!(
            portable_root_state(&text(""), &text("")),
            PortableRoot::Empty
        );
        assert_eq!(
            portable_root_state(&text("AeroFTP URL Handler"), &text("")),
            PortableRoot::Ours
        );
        assert_eq!(
            portable_root_state(&text(WINDOWS_PORTABLE_PROG_DESCRIPTION), &absent),
            PortableRoot::Ours
        );
        // The other values the registration writes follow the same rule.
        let ours = WINDOWS_PORTABLE_PROG_ID;
        assert!(reg_text_is_free_or(&absent, ours));
        assert!(reg_text_is_free_or(&text(""), ours));
        assert!(reg_text_is_free_or(&text("aeroftp.url.portable"), ours));
        assert!(!reg_text_is_free_or(&text("OtherApp.Url"), ours));
        assert!(!reg_text_is_free_or(&dword, ours));
        assert!(!reg_text_is_free_or(&denied, ours));
    }

    #[test]
    fn the_msix_prog_id_is_recognized_through_the_package_family() {
        let exe =
            r"C:\Program Files\WindowsApps\AxpDev.AeroFTP_4.2.9.0_x64__abcd1234efgh5\AeroFTP.exe";
        let full = package_full_name_from_exe(exe).unwrap();
        assert_eq!(full, "AxpDev.AeroFTP_4.2.9.0_x64__abcd1234efgh5");
        let family = package_family_name(full).unwrap();
        assert_eq!(family, "AxpDev.AeroFTP_abcd1234efgh5");
        assert!(aumid_in_family("AxpDev.AeroFTP_abcd1234efgh5!App", &family));
        assert!(!aumid_in_family("Other.App_abcd1234efgh5!App", &family));
        assert!(!aumid_in_family("AxpDev.AeroFTP_abcd1234efgh5", &family));
        assert_eq!(package_full_name_from_exe(r"C:\Tools\AeroFTP.exe"), None);
        assert_eq!(package_family_name("not-a-package"), None);

        // The default check, through an injected registry read of
        // `HKCR\<ProgID>\Application\AppUserModelID`.
        let ours_prog = "AppXq0fevzme2pys62n3e0fbqa7peapykr8v";
        let foreign_prog = "AppX4hxtad77fbk3jkkeerkrm0ze94wjf3s9";
        let no_aumid_prog = "AppXbare00000000000000000000000000";
        let registry = |prog: &str| match prog {
            p if p == ours_prog => Some(format!("{family}!App")),
            p if p == foreign_prog => Some("Other.App_zz99yy88xx77w!App".to_string()),
            _ => None,
        };
        let reads = std::cell::RefCell::new(Vec::new());
        let read = |prog: &str| {
            reads.borrow_mut().push(prog.to_string());
            registry(prog)
        };
        let family = Some(family.as_str());
        assert!(windows_choice_is_ours(ours_prog, true, family, read));
        assert!(!windows_choice_is_ours(foreign_prog, true, family, read));
        assert!(!windows_choice_is_ours(no_aumid_prog, true, family, read));
        assert_eq!(*reads.borrow(), [ours_prog, foreign_prog, no_aumid_prog]);
        // The classic ProgIDs are the classic build's, without a registry
        // read.
        for classic in ["AeroFTP.Url", "AeroFTP.Url.Portable"] {
            assert!(windows_choice_is_ours(classic, false, None, read));
            assert!(windows_choice_is_ours(classic, false, family, read));
        }
        assert_eq!(reads.borrow().len(), 3);
        // The packaged build does not take them: `AeroFTP.Url` launches the
        // classic executable, not the package, whether or not the family is
        // known, and even if its key claimed the family's AUMID.
        let claims_family = |_: &str| family.map(|family| format!("{family}!App"));
        for classic in ["AeroFTP.Url", "aeroftp.url", "AeroFTP.Url.Portable"] {
            assert!(!windows_choice_is_ours(
                classic,
                true,
                family,
                claims_family
            ));
            assert!(!windows_choice_is_ours(classic, true, None, claims_family));
        }
        // A classic build never takes the generated ProgID; a packaged build
        // whose family cannot be read takes none; a ProgID naming another key
        // is not read.
        assert!(!windows_choice_is_ours(ours_prog, false, family, read));
        assert!(!windows_choice_is_ours(ours_prog, false, None, read));
        assert!(!windows_choice_is_ours(ours_prog, true, None, read));
        assert!(!windows_choice_is_ours(
            r"AppX\..\Other",
            true,
            family,
            read
        ));
        assert!(!windows_choice_is_ours("", true, family, read));
        assert_eq!(reads.borrow().len(), 3);
    }

    #[test]
    fn the_portable_choice_is_the_default_only_for_the_running_portable_copy() {
        let probes = std::cell::Cell::new(0);
        let current = || {
            probes.set(probes.get() + 1);
            true
        };
        let stale = || {
            probes.set(probes.get() + 1);
            false
        };
        let no_aumid = |_: &str| None;
        let family = "AxpDev.AeroFTP_abcd1234efgh5";
        // An installed or packaged build never counts the portable ProgID,
        // whether the portable executable still runs or was removed, and it
        // never reads the portable registration to decide.
        for prog in ["AeroFTP.Url.Portable", "aeroftp.url.portable"] {
            for (packaged, msix) in [(false, None), (true, Some(family))] {
                assert!(!windows_choice_is_default(
                    prog, false, stale, packaged, msix, no_aumid
                ));
                assert!(!windows_choice_is_default(
                    prog, false, current, packaged, msix, no_aumid
                ));
            }
        }
        assert_eq!(probes.get(), 0);
        // The running portable copy keeps the exact-command check.
        assert!(windows_choice_is_default(
            "AeroFTP.Url.Portable",
            true,
            current,
            false,
            None,
            no_aumid
        ));
        assert!(!windows_choice_is_default(
            "AeroFTP.Url.Portable",
            true,
            stale,
            false,
            None,
            no_aumid
        ));
        assert_eq!(probes.get(), 2);
        // The installed ProgID launches the installed copy: the default for
        // an installed build, not for a portable or a packaged one.
        assert!(windows_choice_is_default(
            "AeroFTP.Url",
            false,
            current,
            false,
            None,
            no_aumid
        ));
        assert!(!windows_choice_is_default(
            "AeroFTP.Url",
            true,
            current,
            false,
            None,
            no_aumid
        ));
        // The MSIX-generated ProgID counts for the packaged build only.
        let msix_prog = "AppXq0fevzme2pys62n3e0fbqa7peapykr8v";
        let aumid = |_: &str| Some(format!("{family}!App"));
        assert!(windows_choice_is_default(
            msix_prog,
            false,
            current,
            true,
            Some(family),
            aumid
        ));
        assert!(!windows_choice_is_default(
            "AeroFTP.Url",
            false,
            current,
            true,
            Some(family),
            aumid
        ));
        assert!(!windows_choice_is_default(
            msix_prog, false, current, true, None, aumid
        ));
        assert!(!windows_choice_is_default(
            msix_prog, false, current, false, None, aumid
        ));
        assert!(!windows_choice_is_default(
            "OtherApp.Url",
            false,
            current,
            true,
            Some(family),
            no_aumid
        ));
        assert_eq!(probes.get(), 2);
    }

    #[test]
    fn the_user_choice_is_read_from_the_url_associations_key() {
        assert_eq!(
            windows_userchoice_key("sftp"),
            r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\sftp\UserChoice"
        );
        // The MSI association test reads the same key on a real install.
        let msi_test = include_str!("../../scripts/test-windows-msi-associations.ps1");
        assert!(msi_test.contains(&windows_userchoice_key("$scheme")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_exec_escaping_quotes_and_escapes_reserved_characters() {
        assert_eq!(
            desktop_exec_escape("/opt/Aero FTP/aeroftp").unwrap(),
            "\"/opt/Aero FTP/aeroftp\""
        );
        assert_eq!(
            desktop_exec_escape("/tmp/$100%\\`x`/a\"b").unwrap(),
            r#""/tmp/\\$100%%\\\\\\`x\\`/a\\"b""#
        );
        assert!(desktop_exec_escape("/tmp/a\nb").is_err());
        assert!(desktop_exec_escape("/tmp/a\u{7f}b").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_entry_uses_desktop_open_and_the_full_catalog() {
        let entry = appimage_desktop_entry(
            Path::new("/home/user/My Apps/AeroFTP.AppImage"),
            &schemes().unwrap(),
        )
        .unwrap();
        assert!(entry.contains("Exec=\"/home/user/My Apps/AeroFTP.AppImage\" --desktop-open %U"));
        assert!(entry.contains("MimeType=x-scheme-handler/ftp;"));
        assert!(entry.contains("x-scheme-handler/s3;"));
        assert!(appimage_desktop_entry(Path::new("relative/AppImage"), &["ftp".into()]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn url_handling_desktop_entries_are_recognized() {
        let main = |exec: &str| format!("[Desktop Entry]\nName=AeroFTP\n{exec}\n");
        assert!(desktop_entry_handles_urls(&main(
            "Exec=aeroftp --desktop-open %U"
        )));
        assert!(desktop_entry_handles_urls(&main(
            "Exec=aeroftp --desktop-open %u"
        )));
        assert!(desktop_entry_handles_urls(&main(
            "Exec=aeroftp --url-handler %u"
        )));
        assert!(!desktop_entry_handles_urls(&main(
            "Exec=aeroftp --url-handler"
        )));
        // The flag must come first and be followed by its field code alone,
        // as open_request::from_argv reads it: a handler flag after another
        // argument fails the whole argv closed, `--url-handler` takes exactly
        // one URL (so not `%U`), and anything after `--desktop-open %U` is
        // read as one more target.
        for misplaced in [
            "Exec=aeroftp %U --url-handler",
            "Exec=aeroftp %U --desktop-open",
            "Exec=aeroftp --profile x --desktop-open %U",
            "Exec=aeroftp --url-handler %U",
            "Exec=aeroftp --url-handler %u extra",
            "Exec=aeroftp --desktop-open %U --profile x",
            "Exec=aeroftp --desktop-open %F",
            "Exec=aeroftp --desktop-open @@u %U @@",
        ] {
            assert!(!desktop_entry_handles_urls(&main(misplaced)), "{misplaced}");
        }
        assert!(!desktop_entry_handles_urls(&main("Exec=aeroftp %f")));
        assert!(!desktop_entry_handles_urls(&main("Exec=aeroftp")));
        // A handler token in a comment does not count; only the Exec line does.
        assert!(!desktop_entry_handles_urls(&main(
            "#Exec=aeroftp --desktop-open %U\nExec=aeroftp %f"
        )));
        assert!(desktop_entry_handles_urls(&main(
            "# generated entry\nExec=aeroftp --desktop-open %U"
        )));
        // Only the main group counts: a desktop action that passes URLs does
        // not make an entry whose own Exec takes files a URL handler.
        assert!(!desktop_entry_handles_urls(
            "[Desktop Entry]\nExec=aeroftp %f\n\n[Desktop Action open]\nExec=aeroftp --desktop-open %U\n"
        ));
        assert!(!desktop_entry_handles_urls(
            "Exec=aeroftp --desktop-open %U"
        ));
        // The entries AeroFTP ships verify as they are.
        for shipped in [
            include_str!("../../app.aeroftp.AeroFTP.desktop"),
            include_str!("../../snap/gui/aeroftp.desktop"),
        ] {
            assert!(desktop_entry_handles_urls(shipped));
        }
        // The executable is verified too: another program with the same
        // arguments is not an AeroFTP entry.
        let none: [String; 0] = [];
        for foreign in [
            "Exec=/usr/bin/other --desktop-open %U",
            "Exec=\"/opt/My Apps/Other.AppImage\" --desktop-open %U",
            "Exec=env AEROFTP=1 other --desktop-open %U",
            "Exec=flatpak run org.example.Other --desktop-open @@u %U @@",
            "Exec=aeroftp-helper --desktop-open %U",
            // The app id is the first non-option argument after `run`: here
            // another app runs and receives AeroFTP's id as an argument.
            "Exec=flatpak run org.example.Other app.aeroftp.AeroFTP --desktop-open %U",
            "Exec=flatpak run --file-forwarding org.example.Other app.aeroftp.AeroFTP --desktop-open @@u %U @@",
            // Another command inside AeroFTP's sandbox is not AeroFTP.
            "Exec=flatpak run --command=sh app.aeroftp.AeroFTP --desktop-open %U",
            "Exec=flatpak run --command sh app.aeroftp.AeroFTP --desktop-open %U",
            // Without file forwarding flatpak passes the markers literally.
            "Exec=flatpak run app.aeroftp.AeroFTP --desktop-open @@u %U @@",
            "Exec=flatpak app.aeroftp.AeroFTP --desktop-open %U",
            "Exec=env -S aeroftp --desktop-open %U",
            "Exec=env AEROFTP=1",
        ] {
            assert!(
                !desktop_entry_handles_urls_for(&main(foreign), &none),
                "{foreign}"
            );
        }
        for packaged in [
            "Exec=/usr/bin/aeroftp --desktop-open %U",
            "Exec=env BAMF_DESKTOP_FILE_HINT=/var/lib/snapd/desktop/applications/aeroftp_aeroftp.desktop /snap/bin/aeroftp --desktop-open %U",
            "Exec=/usr/bin/flatpak run --branch=stable --arch=x86_64 --command=aeroftp --file-forwarding app.aeroftp.AeroFTP --desktop-open @@u %U @@",
            "Exec=flatpak run app.aeroftp.AeroFTP --desktop-open %U",
            "Exec=flatpak --user run -- app.aeroftp.AeroFTP --url-handler %u",
            "Exec=env -i -u LANG PATH=/usr/bin aeroftp --desktop-open %U",
            "Exec=\"/home/user/My Apps/AeroFTP-4.2.9.AppImage\" --desktop-open %U",
        ] {
            assert!(desktop_entry_handles_urls_for(&main(packaged), &none), "{packaged}");
        }
        // A renamed AppImage counts only as the file this process runs from.
        let renamed = main("Exec=\"/home/user/Apps/ftp.AppImage\" --desktop-open %U");
        assert!(!desktop_entry_handles_urls_for(&renamed, &none));
        assert!(desktop_entry_handles_urls_for(
            &renamed,
            &["/home/user/Apps/ftp.AppImage".to_string()]
        ));
        assert_eq!(
            desktop_exec_args(r#""/a b/c\"d" --x %U"#),
            ["/a b/c\"d", "--x", "%U"]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn each_appimage_keeps_the_scheme_it_was_made_default_for() {
        let apps = tempfile::tempdir().unwrap();
        let dirs = vec![apps.path().to_path_buf()];
        let first = Path::new("/opt/a/AeroFTP.AppImage");
        let second = Path::new("/home/user/b/AeroFTP.AppImage");
        let schemes = schemes().unwrap();
        // A stand-in for the XDG default store: `x-scheme-handler/<scheme>`
        // to desktop id, written only through the injected setter.
        let defaults = std::cell::RefCell::new(BTreeMap::<String, String>::new());
        let set = |desktop_id: &str, scheme: &str| -> Result<(), String> {
            defaults
                .borrow_mut()
                .insert(format!("x-scheme-handler/{scheme}"), desktop_id.to_string());
            Ok(())
        };
        // FTP made default from the first copy, then SFTP from the second.
        make_appimage_default(first, "ftp", &schemes, apps.path(), &dirs, set).unwrap();
        make_appimage_default(second, "sftp", &schemes, apps.path(), &dirs, set).unwrap();
        // Resolve the final map the way a launcher does: scheme to desktop id,
        // desktop id to its effective file, file to its main Exec.
        let exec_for = |scheme: &str| {
            let id = defaults.borrow()[&format!("x-scheme-handler/{scheme}")].clone();
            assert!(id.starts_with(APPIMAGE_DESKTOP_ID_PREFIX) && id.ends_with(".desktop"));
            let path = effective_desktop_path(&id, &dirs).unwrap();
            let content = std::fs::read_to_string(path).unwrap();
            (
                id,
                desktop_main_value(&content, "Exec").unwrap().to_string(),
            )
        };
        let (ftp_id, ftp_exec) = exec_for("ftp");
        let (sftp_id, sftp_exec) = exec_for("sftp");
        assert_ne!(ftp_id, sftp_id);
        assert_eq!(ftp_id, appimage_desktop_id(first));
        assert_eq!(sftp_id, appimage_desktop_id(second));
        assert_eq!(ftp_exec, "\"/opt/a/AeroFTP.AppImage\" --desktop-open %U");
        assert_eq!(
            sftp_exec,
            "\"/home/user/b/AeroFTP.AppImage\" --desktop-open %U"
        );
        assert_eq!(defaults.borrow().len(), 2);
        // Each copy reports Default only for the scheme that opens in it:
        // FTP opens the first copy, so the second offers Make default for
        // it, though the first copy's entry passes URLs to AeroFTP too.
        let reports_default = |appimage: &Path, scheme: &str| {
            let handler = defaults.borrow()[&format!("x-scheme-handler/{scheme}")].clone();
            handler_opens_this_copy(&handler, Some(appimage), &dirs, &[])
        };
        assert!(reports_default(first, "ftp"));
        assert!(!reports_default(second, "ftp"));
        assert!(reports_default(second, "sftp"));
        assert!(!reports_default(first, "sftp"));
        // Nor does an installed AeroFTP's id count for a running AppImage.
        assert!(!handler_opens_this_copy(
            "app.aeroftp.AeroFTP.desktop",
            Some(first),
            &dirs,
            &["app.aeroftp.AeroFTP.desktop"]
        ));
        // An installed copy (no AppImage) counts its own verified id only:
        // an AppImage's entry opens that AppImage, so the installed copy
        // still offers Make default for the scheme.
        assert!(!handler_opens_this_copy(
            &ftp_id,
            None,
            &dirs,
            &["app.aeroftp.AeroFTP.desktop"]
        ));
        assert!(handler_opens_this_copy(
            "app.aeroftp.AeroFTP.desktop",
            None,
            &dirs,
            &["app.aeroftp.AeroFTP.desktop"]
        ));
        // The same copy keeps its id when it takes another scheme.
        make_appimage_default(first, "s3", &schemes, apps.path(), &dirs, set).unwrap();
        assert_eq!(defaults.borrow()["x-scheme-handler/s3"], ftp_id);
        assert_eq!(exec_for("sftp").1, sftp_exec);
        // A foreign file at the id is kept, and no default is assigned.
        std::fs::write(
            apps.path().join(&ftp_id),
            "[Desktop Entry]\nName=Other\nExec=other %U\n",
        )
        .unwrap();
        assert!(make_appimage_default(first, "scp", &schemes, apps.path(), &dirs, set).is_err());
        assert!(!defaults.borrow().contains_key("x-scheme-handler/scp"));
        assert!(exec_for("ftp").1.starts_with("other"));
        // The id alone is not enough: its effective entry now launches
        // something else, so the first copy no longer reports Default.
        assert!(!reports_default(first, "ftp"));
        // An entry shadowed earlier in the search order is not assigned.
        let earlier = tempfile::tempdir().unwrap();
        std::fs::write(
            earlier.path().join(&sftp_id),
            "[Desktop Entry]\nName=AeroFTP\nExec=aeroftp %f\n",
        )
        .unwrap();
        let shadowed = vec![earlier.path().to_path_buf(), apps.path().to_path_buf()];
        assert!(
            make_appimage_default(second, "dav", &schemes, apps.path(), &shadowed, set).is_err()
        );
        assert!(!defaults.borrow().contains_key("x-scheme-handler/dav"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_string_escapes_are_decoded_before_exec_quoting() {
        assert_eq!(
            desktop_string_unescape(r"a\sb\tc\nd\re\\f").as_deref(),
            Some("a b\tc\nd\re\\f")
        );
        assert_eq!(
            desktop_string_unescape(r#""/a\\$b""#).as_deref(),
            Some(r#""/a\$b""#)
        );
        // GLib rejects any other escape and a trailing backslash.
        for invalid in [r"/a\$b", r"/a\;b", r"/a\"] {
            assert_eq!(desktop_string_unescape(invalid), None, "{invalid}");
        }
        assert_eq!(desktop_exec_literal("/a%%b%%").as_deref(), Some("/a%b%"));
        for coded in ["%U", "/a%b", "/a%"] {
            assert_eq!(desktop_exec_literal(coded), None, "{coded}");
        }
        // An Exec with an invalid string escape is no entry at all.
        let invalid = "[Desktop Entry]\nExec=\"/opt/AeroFTP\\$.AppImage\" --desktop-open %U\n";
        assert_eq!(desktop_main_exec_args(invalid), None);
        assert!(!desktop_entry_handles_urls_for(invalid, &[]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_appimage_path_with_escaped_characters_verifies_on_assignment_and_reuse() {
        let apps = tempfile::tempdir().unwrap();
        let dirs = vec![apps.path().to_path_buf()];
        let schemes = schemes().unwrap();
        // A renamed AppImage, recognized only by its exact path, whose path
        // needs both escaping levels: `$`, `` ` ``, `"` and `\` are quoted
        // with a backslash that the string type escapes again, and `%` is
        // doubled.
        let path = "/home/user/$HOME 100%/a\\b \"q\" `x`/ftp.AppImage";
        let appimage = Path::new(path);
        let defaults = std::cell::RefCell::new(BTreeMap::<String, String>::new());
        let set = |desktop_id: &str, scheme: &str| -> Result<(), String> {
            defaults
                .borrow_mut()
                .insert(scheme.to_string(), desktop_id.to_string());
            Ok(())
        };
        let id = appimage_desktop_id(appimage);
        let entry = apps.path().join(&id);
        // First assignment: the written entry reads back as this path.
        make_appimage_default(appimage, "ftp", &schemes, apps.path(), &dirs, set).unwrap();
        assert_eq!(defaults.borrow()["ftp"], id);
        let written = std::fs::read_to_string(&entry).unwrap();
        assert!(desktop_main_value(&written, "Exec")
            .unwrap()
            .starts_with(r#""/home/user/\\$HOME 100%%/a\\\\b \\"q\\" \\`x\\`/ftp.AppImage""#));
        let args = desktop_main_exec_args(&written).unwrap();
        assert_eq!(desktop_exec_literal(&args[0]).as_deref(), Some(path));
        assert_eq!(args[1..], ["--desktop-open", "%U"]);
        assert!(desktop_entry_launches_appimage(&written, appimage));
        // The status check of the running copy matches it too, and only it.
        assert!(desktop_entry_handles_urls_for(
            &written,
            &[path.to_string()]
        ));
        assert!(!desktop_entry_handles_urls_for(&written, &[]));
        // Reuse: the same copy takes another scheme through the same entry,
        // which it recognizes as its own and rewrites in place.
        make_appimage_default(appimage, "sftp", &schemes, apps.path(), &dirs, set).unwrap();
        assert_eq!(defaults.borrow()["sftp"], id);
        assert_eq!(defaults.borrow()["ftp"], id);
        assert_eq!(std::fs::read_to_string(&entry).unwrap(), written);
        let entries = std::fs::read_dir(apps.path())
            .unwrap()
            .filter(|file| {
                file.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "desktop")
            })
            .count();
        assert_eq!(entries, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_aeroftp_entry_launching_another_copy_is_never_replaced() {
        let apps = tempfile::tempdir().unwrap();
        let dirs = vec![apps.path().to_path_buf()];
        let schemes = schemes().unwrap();
        let appimage = Path::new("/opt/a/AeroFTP.AppImage");
        let entry = apps.path().join(appimage_desktop_id(appimage));
        let set_calls = std::cell::Cell::new(0);
        let set = |_: &str, _: &str| -> Result<(), String> {
            set_calls.set(set_calls.get() + 1);
            Ok(())
        };
        // An AeroFTP-named, URL-handling entry at this AppImage's id that
        // launches another AeroFTP copy: an AppImage elsewhere, or the
        // installed binary.
        for (other, target) in [
            (
                "\"/opt/b/AeroFTP.AppImage\" --desktop-open %U",
                "/opt/b/AeroFTP.AppImage",
            ),
            ("aeroftp --desktop-open %U", "aeroftp"),
        ] {
            let foreign =
                format!("[Desktop Entry]\nType=Application\nName=AeroFTP\nExec={other}\n");
            assert!(desktop_entry_handles_urls_for(&foreign, &[]), "{other}");
            assert!(
                !desktop_entry_launches_appimage(&foreign, appimage),
                "{other}"
            );
            std::fs::write(&entry, &foreign).unwrap();
            let err = make_appimage_default(appimage, "ftp", &schemes, apps.path(), &dirs, set)
                .unwrap_err();
            assert!(err.contains("Refusing to overwrite"), "{err}");
            assert!(write_appimage_entry(apps.path(), appimage, &schemes).is_err());
            // The original target is preserved and no default was assigned.
            let kept = std::fs::read_to_string(&entry).unwrap();
            assert_eq!(kept, foreign);
            assert_eq!(desktop_main_exec_args(&kept).unwrap()[0], target);
            assert_eq!(set_calls.get(), 0);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn effective_desktop_file_is_the_first_existing_in_xdg_order() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let dirs = vec![first.path().to_path_buf(), second.path().to_path_buf()];
        let root = tempfile::tempdir().unwrap();
        let layout = NativeLayout::new(root.path());
        let this = layout.running(&layout.gui, &[&layout.bin]);
        let id = "app.aeroftp.AeroFTP.desktop";
        // The second copy handles URLs, but the first existing file shadows
        // it, so the id is not verified and the effective path is the first.
        std::fs::write(
            second.path().join(id),
            "[Desktop Entry]\nExec=aeroftp --desktop-open %U\n",
        )
        .unwrap();
        std::fs::write(first.path().join(id), "[Desktop Entry]\nExec=aeroftp %f\n").unwrap();
        assert_eq!(
            effective_desktop_path(id, &dirs),
            Some(first.path().join(id))
        );
        assert!(!verified_linux_desktop_ids(&dirs, &this).contains(&id));
        // Once the effective entry passes URLs, it verifies.
        std::fs::write(
            first.path().join(id),
            "[Desktop Entry]\nExec=aeroftp --desktop-open %U\n",
        )
        .unwrap();
        assert!(verified_linux_desktop_ids(&dirs, &this).contains(&id));
        // A local entry at the package's id that starts an AeroFTP AppImage
        // hands links to that AppImage: the id is not this install's then,
        // directly or behind `env`.
        for exec in [
            "/opt/AeroFTP.AppImage --desktop-open %U",
            "env APPIMAGELAUNCHER_DISABLE=1 /opt/AeroFTP.AppImage --desktop-open %U",
        ] {
            std::fs::write(
                first.path().join(id),
                format!("[Desktop Entry]\nExec={exec}\n"),
            )
            .unwrap();
            assert!(
                !verified_linux_desktop_ids(&dirs, &this).contains(&id),
                "{exec}"
            );
        }
        // This process's own file still counts, whatever its name.
        let appimage = ThisInstall::new(
            vec!["/opt/AeroFTP.AppImage".to_string()],
            Some(layout.bin.clone().into_os_string()),
            &[],
        );
        assert!(exec_launches_this_install(
            &args("/opt/AeroFTP.AppImage %U"),
            &appimage
        ));
        assert!(!exec_launches_this_install(
            &args("/home/u/AeroFTP-4.AppImage %U"),
            &appimage
        ));
        assert!(exec_launches_this_install(&args("aeroftp %U"), &this));
        assert_eq!(effective_desktop_path("missing.desktop", &dirs), None);
    }

    // A native install that also sees the Flatpak's export: the export sits
    // at the first of the package ids and its `flatpak run` passes URLs to
    // AeroFTP, but to the sandboxed copy. Status and assignment both go by
    // the native entry; the parser still reads the export as AeroFTP's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_native_install_never_takes_the_flatpak_export_for_its_own() {
        let user = tempfile::tempdir().unwrap();
        let exports = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        let dirs = vec![
            user.path().to_path_buf(),
            exports.path().to_path_buf(),
            system.path().to_path_buf(),
        ];
        let root = tempfile::tempdir().unwrap();
        let layout = NativeLayout::new(root.path());
        let this = layout.running(&layout.gui, &[&layout.bin]);
        let flatpak_id = "app.aeroftp.AeroFTP.desktop";
        let native_id = "AeroFTP.desktop";
        let export = "[Desktop Entry]\nName=AeroFTP\nExec=/usr/bin/flatpak run --branch=stable --arch=x86_64 --command=aeroftp --file-forwarding app.aeroftp.AeroFTP --desktop-open @@u %U @@\n";
        std::fs::write(exports.path().join(flatpak_id), export).unwrap();
        std::fs::write(
            system.path().join(native_id),
            "[Desktop Entry]\nName=AeroFTP\nExec=aeroftp --desktop-open %U\n",
        )
        .unwrap();
        assert!(
            desktop_entry_handles_urls(export),
            "the parser keeps Flatpak"
        );
        // Status: with the Flatpak as the default this copy is not the
        // default and still offers Make default. Assignment: the native id,
        // not the export listed before it. Both are read together, so a
        // failure shows what each chose.
        let status =
            |handler: &str| linux_os_info(Some(handler.to_string()), false, None, &dirs, &this);
        let flatpak = status(flatpak_id);
        let assigned = std::cell::RefCell::new(Vec::new());
        make_installed_default("ftp", &dirs, &this, |id, scheme| {
            assigned
                .borrow_mut()
                .push((id.to_string(), scheme.to_string()));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            (flatpak.is_default, assigned.into_inner()),
            (false, vec![(native_id.to_string(), "ftp".to_string())])
        );
        assert!(flatpak.can_make_default);
        assert_eq!(flatpak.managed_by, "xdg-mime");
        assert!(status(native_id).is_default);
        assert_eq!(verified_linux_desktop_ids(&dirs, &this), [native_id]);
        // With the export alone, this copy has nothing of its own to assign.
        std::fs::remove_file(system.path().join(native_id)).unwrap();
        assert!(!status(flatpak_id).is_default);
        assert!(!status(flatpak_id).can_make_default);
        assert!(make_installed_default("ftp", &dirs, &this, |_, _| panic!("assigned")).is_err());
        // A sandboxed install reports the sandbox whatever the default.
        let sandboxed = linux_os_info(Some(flatpak_id.to_string()), true, None, &dirs, &this);
        assert!(!sandboxed.is_default && !sandboxed.can_make_default);
        assert_eq!(sandboxed.managed_by, "sandbox");
    }

    // The same holds for a Snap launcher at one of the package ids (snapd
    // exports its own entry as `aeroftp_aeroftp.desktop`, so only a local
    // copy lands there) and for a Flatpak behind `env`: each starts another
    // install, while this copy's own program is still this install.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_snap_launcher_or_a_wrapped_flatpak_is_another_install() {
        let user = tempfile::tempdir().unwrap();
        let dirs = vec![user.path().to_path_buf()];
        let root = tempfile::tempdir().unwrap();
        let layout = NativeLayout::new(root.path());
        let this = layout.running(&layout.gui, &[&layout.bin]);
        let id = "AeroFTP.desktop";
        for exec in [
            "/snap/bin/aeroftp --desktop-open %U",
            "env BAMF_DESKTOP_FILE_HINT=/var/lib/snapd/desktop/applications/aeroftp_aeroftp.desktop /snap/bin/aeroftp --desktop-open %U",
            "env FOO=1 flatpak run app.aeroftp.AeroFTP --desktop-open %U",
            "flatpak run app.aeroftp.AeroFTP --desktop-open %U",
        ] {
            let entry = format!("[Desktop Entry]\nExec={exec}\n");
            assert!(desktop_entry_handles_urls(&entry), "the parser keeps {exec}");
            std::fs::write(user.path().join(id), entry).unwrap();
            assert!(verified_linux_desktop_ids(&dirs, &this).is_empty(), "{exec}");
        }
        std::fs::write(
            user.path().join(id),
            format!(
                "[Desktop Entry]\nExec={} --desktop-open %U\n",
                layout.dispatcher.display()
            ),
        )
        .unwrap();
        assert_eq!(verified_linux_desktop_ids(&dirs, &this), [id]);
        // A Flatpak or Snap launcher is another install even when listed as
        // this process's own path: only the path itself counts, not its
        // name.
        let own = ThisInstall::new(
            vec!["/usr/bin/aeroftp".to_string()],
            Some(layout.bin.clone().into_os_string()),
            &[],
        );
        assert!(exec_launches_this_install(
            &args("/usr/bin/aeroftp %U"),
            &own
        ));
        assert!(!exec_launches_this_install(
            &args("/usr/bin/flatpak run app.aeroftp.AeroFTP %U"),
            &own
        ));
        assert!(!exec_launches_this_install(
            &args("/snap/bin/aeroftp %U"),
            &own
        ));
    }

    /// A native layout under `root`: the packaged dispatcher at
    /// `usr/bin/aeroftp` with the GUI it starts at
    /// `usr/lib/aeroftp/aeroftp.bin`, and a second, standalone native
    /// install at `opt/other/aeroftp`. Every file is an empty executable.
    #[cfg(target_os = "linux")]
    struct NativeLayout {
        bin: PathBuf,
        dispatcher: PathBuf,
        gui: PathBuf,
        other_dir: PathBuf,
        other: PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl NativeLayout {
        fn new(root: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let bin = root.join("usr/bin");
            let other_dir = root.join("opt/other");
            let layout = Self {
                dispatcher: bin.join("aeroftp"),
                gui: root.join("usr/lib/aeroftp/aeroftp.bin"),
                other: other_dir.join("aeroftp"),
                bin,
                other_dir,
            };
            for file in [&layout.dispatcher, &layout.gui, &layout.other] {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, b"").unwrap();
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            layout
        }

        /// The process running from `exe`, with `path` as the launcher's
        /// `PATH` and this layout's dispatcher as the packaged one.
        fn running(&self, exe: &Path, path: &[&PathBuf]) -> ThisInstall {
            ThisInstall::new(
                vec![exe.to_string_lossy().into_owned()],
                Some(std::env::join_paths(path).unwrap()),
                &[&self.dispatcher],
            )
        }
    }

    #[cfg(target_os = "linux")]
    fn args(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_string).collect()
    }

    // Two native installs on one system: the packaged one (dispatcher to
    // GUI) and another under /opt, whose user-local entry sits at the first
    // package id. Each running copy reports Default and assigns only for the
    // entry that starts itself, whatever the other entry's basename.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_running_native_install_is_default_or_assigned() {
        let root = tempfile::tempdir().unwrap();
        let layout = NativeLayout::new(root.path());
        let user = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        let dirs = vec![user.path().to_path_buf(), system.path().to_path_buf()];
        let other_id = "app.aeroftp.AeroFTP.desktop";
        let packaged_id = "AeroFTP.desktop";
        let entry = |program: &Path| {
            format!(
                "[Desktop Entry]\nName=AeroFTP\nExec={} --desktop-open %U\n",
                program.display()
            )
        };
        std::fs::write(user.path().join(other_id), entry(&layout.other)).unwrap();
        std::fs::write(system.path().join(packaged_id), entry(&layout.dispatcher)).unwrap();
        let packaged = layout.running(&layout.gui, &[&layout.bin]);
        let other = layout.running(&layout.other, &[&layout.bin]);
        for (this, own_id, foreign_id) in [
            (&packaged, packaged_id, other_id),
            (&other, other_id, packaged_id),
        ] {
            let status = |handler: &str| {
                let info = linux_os_info(Some(handler.to_string()), false, None, &dirs, this);
                (info.is_default, info.can_make_default)
            };
            let assigned = std::cell::RefCell::new(Vec::new());
            make_installed_default("sftp", &dirs, this, |id, scheme| {
                assigned
                    .borrow_mut()
                    .push((id.to_string(), scheme.to_string()));
                Ok(())
            })
            .unwrap();
            assert_eq!(
                (
                    status(own_id),
                    status(foreign_id),
                    assigned.into_inner(),
                    verified_linux_desktop_ids(&dirs, this),
                ),
                (
                    (true, true),
                    (false, true),
                    vec![(own_id.to_string(), "sftp".to_string())],
                    vec![own_id],
                ),
                "running {own_id}"
            );
        }
    }

    // The packaged dispatcher counts as this install only through the GUI it
    // resolves, and a bare `aeroftp` only through the file the launcher's
    // PATH (or an `env` prefix's) finds.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_dispatcher_and_a_bare_name_resolve_to_the_running_install() {
        let root = tempfile::tempdir().unwrap();
        let layout = NativeLayout::new(root.path());
        let packaged = layout.running(&layout.gui, &[&layout.bin]);
        let other = layout.running(&layout.other, &[&layout.bin]);
        let dispatcher = format!("{} --desktop-open %U", layout.dispatcher.display());
        assert!(exec_launches_this_install(&args(&dispatcher), &packaged));
        assert!(!exec_launches_this_install(&args(&dispatcher), &other));
        // Through a symlinked directory, as `/bin` on a merged-usr system.
        std::os::unix::fs::symlink(&layout.bin, root.path().join("bin")).unwrap();
        let merged = format!(
            "{}/aeroftp --desktop-open %U",
            root.path().join("bin").display()
        );
        assert!(exec_launches_this_install(&args(&merged), &packaged));
        // A dispatcher-shaped file that is not the packaged dispatcher is
        // only itself, so it does not map to the GUI.
        let unlisted = ThisInstall::new(packaged.own.clone(), packaged.search_path.clone(), &[]);
        assert!(!exec_launches_this_install(&args(&dispatcher), &unlisted));
        // The standalone install never maps to the packaged GUI, even though
        // the dispatcher's last fallback is /usr/lib/aeroftp.
        let standalone = format!("{} --desktop-open %U", layout.other.display());
        assert!(!exec_launches_this_install(&args(&standalone), &packaged));
        assert!(exec_launches_this_install(&args(&standalone), &other));
        // A bare name is the first match in PATH order.
        let bare = args("aeroftp --desktop-open %U");
        let with_path = |dirs: &[&PathBuf]| layout.running(&layout.gui, dirs);
        assert!(exec_launches_this_install(
            &bare,
            &with_path(&[&layout.bin, &layout.other_dir])
        ));
        assert!(!exec_launches_this_install(
            &bare,
            &with_path(&[&layout.other_dir, &layout.bin])
        ));
        // An `env` prefix sets, clears or keeps the PATH the name is looked
        // up in; a line that runs with no PATH fails closed.
        let shadowed = with_path(&[&layout.other_dir]);
        let env_path = format!(
            "env PATH={} aeroftp --desktop-open %U",
            layout.bin.display()
        );
        assert!(exec_launches_this_install(&args(&env_path), &shadowed));
        assert!(!exec_launches_this_install(
            &args("env FOO=1 aeroftp --desktop-open %U"),
            &shadowed
        ));
        for no_path in [
            "env -i aeroftp --desktop-open %U",
            "env -u PATH aeroftp --desktop-open %U",
        ] {
            assert!(
                !exec_launches_this_install(&args(no_path), &packaged),
                "{no_path}"
            );
        }
        assert!(!exec_launches_this_install(
            &bare,
            &ThisInstall::new(packaged.own.clone(), None, &[&layout.dispatcher])
        ));
        // A relative PATH entry before the match, or a relative program,
        // fails closed.
        assert!(!exec_launches_this_install(
            &bare,
            &ThisInstall::new(
                packaged.own.clone(),
                Some(
                    std::env::join_paths([
                        std::ffi::OsStr::new("relative"),
                        layout.bin.as_os_str()
                    ])
                    .unwrap()
                ),
                &[&layout.dispatcher],
            )
        ));
        assert!(!exec_launches_this_install(
            &args("usr/bin/aeroftp --desktop-open %U"),
            &packaged
        ));
    }

    // A running copy whose binary a package update replaced resolves to the
    // updated file at the same path: the same install.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_running_copy_whose_binary_an_update_replaced_still_knows_its_install() {
        let root = tempfile::tempdir().unwrap();
        let gui = root.path().join("aeroftp.bin");
        std::fs::write(&gui, b"").unwrap();
        let canonical = std::fs::canonicalize(&gui).unwrap();
        // What /proc/self/exe reads once the package manager replaced the file.
        let deleted = format!("{} (deleted)", gui.display());
        let this = ThisInstall::new(vec![deleted.clone()], None, &[]);
        assert_eq!(this.resolved, vec![canonical.clone()]);
        assert_eq!(resolve_own_executable(Path::new(&deleted)), Some(canonical));
        // Only that suffix is read so; a missing file stays unresolved.
        let missing = root.path().join("gone (removed)");
        assert_eq!(resolve_own_executable(&missing), None);
        std::fs::remove_file(&gui).unwrap();
        assert_eq!(resolve_own_executable(Path::new(&deleted)), None);
    }

    // The production identity names the packaged dispatcher, whose GUI
    // target is the packaged GUI path.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_shipped_dispatcher_maps_to_the_packaged_gui() {
        use cli_dispatch::{candidate_targets, DispatchRoute};
        assert_eq!(SHIPPED_DISPATCHER, "/usr/bin/aeroftp");
        let dispatcher = Path::new(SHIPPED_DISPATCHER);
        let first = candidate_targets(
            dispatcher.parent().unwrap(),
            DispatchRoute::Gui.target_name(),
        )
        .into_iter()
        .next()
        .unwrap();
        assert_eq!(first, Path::new("/usr/bin/../lib/aeroftp/aeroftp.bin"));
        let route = cli_dispatch::route_from_argv(&[
            SHIPPED_DISPATCHER.into(),
            "--desktop-open".into(),
            "%U".into(),
        ]);
        assert_eq!(route, DispatchRoute::Gui);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_probe_requires_the_exe_inside_appdir() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("mount");
        let exe = mount.join("usr/bin/aeroftp.bin");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();
        let appimage = dir.path().join("AeroFTP.AppImage");
        std::fs::write(&appimage, b"").unwrap();
        let resolve = |p: &Path| std::fs::canonicalize(p).ok();
        assert_eq!(
            running_appimage(
                Some(appimage.as_os_str()),
                Some(mount.as_os_str()),
                &exe,
                resolve,
            ),
            Some(std::fs::canonicalize(&appimage).unwrap())
        );
        assert_eq!(
            running_appimage(
                Some(appimage.as_os_str()),
                Some(dir.path().join("elsewhere").as_os_str()),
                &exe,
                resolve,
            ),
            None
        );
        assert_eq!(
            running_appimage(
                Some("relative".as_ref()),
                Some(mount.as_os_str()),
                &exe,
                resolve
            ),
            None
        );
    }
}
