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
/// URL code.
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
fn desktop_entry_handles_urls_for(content: &str, own: &[String]) -> bool {
    desktop_main_value(content, "Exec").is_some_and(|exec| {
        let args = desktop_exec_args(exec);
        // Flatpak's exported entry wraps the field code: `@@u %U @@`.
        let url_args = args
            .windows(2)
            .any(|pair| pair[0] == "--desktop-open" && pair[1] == "%U")
            || args
                .windows(3)
                .any(|w| w[0] == "--desktop-open" && w[1] == "@@u" && w[2] == "%U")
            || (args.iter().any(|arg| arg == "--url-handler")
                && args.iter().any(|arg| arg == "%U" || arg == "%u"));
        url_args && desktop_exec_runs_aeroftp(&args, own)
    })
}

/// Split an `Exec` value into its arguments, honouring the desktop entry
/// quoting rules (double quotes, backslash escapes inside them).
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

/// True when the program an `Exec` starts is AeroFTP: the `aeroftp` binary
/// (any directory, also behind `env VAR=value` as snapd writes it), the
/// Flatpak app through `flatpak run`, an `AeroFTP*.AppImage`, or the very
/// file this process runs from (a renamed AppImage).
#[cfg(target_os = "linux")]
fn desktop_exec_runs_aeroftp(args: &[String], own: &[String]) -> bool {
    let mut program = args.iter();
    let mut first = program.next();
    if first.is_some_and(|arg| file_name_of(arg) == "env") {
        first = program.find(|arg| !arg.contains('=') && !arg.starts_with('-'));
    }
    let Some(exe) = first else {
        return false;
    };
    let name = file_name_of(exe).to_ascii_lowercase();
    if name == "flatpak" {
        return args
            .iter()
            .any(|arg| matches!(arg.as_str(), "app.aeroftp.AeroFTP" | "com.aeroftp.AeroFTP"));
    }
    name == "aeroftp"
        || (name.starts_with("aeroftp") && name.ends_with(".appimage"))
        || own.iter().any(|path| path == exe)
}

#[cfg(target_os = "linux")]
fn file_name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(target_os = "linux")]
fn effective_entry_handles_urls(id: &str, dirs: &[PathBuf]) -> bool {
    effective_desktop_path(id, dirs)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .is_some_and(|content| desktop_entry_handles_urls(&content))
}

/// Our installed desktop ids whose effective entry passes URLs to AeroFTP.
#[cfg(target_os = "linux")]
fn verified_linux_desktop_ids(dirs: &[PathBuf]) -> Vec<&'static str> {
    LINUX_DESKTOP_IDS
        .iter()
        .copied()
        .filter(|id| effective_entry_handles_urls(id, dirs))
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
/// the id. Installed entries and other AppImages keep their own files, and a
/// foreign file already at this id is kept.
#[cfg(target_os = "linux")]
fn write_appimage_entry(dir: &Path, appimage: &Path, schemes: &[String]) -> Result<String, String> {
    let desktop_id = appimage_desktop_id(appimage);
    let path = dir.join(&desktop_id);
    if path.is_file() {
        let existing = std::fs::read_to_string(&path)
            .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
        let ours = desktop_entry_handles_urls(&existing)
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

#[cfg(target_os = "linux")]
fn os_info_for_scheme(scheme: &str) -> OsInfo {
    let current_handler = xdg_mime_query_default(scheme);
    let dirs = linux_application_dirs();
    let verified = verified_linux_desktop_ids(&dirs);
    let is_default = current_handler.as_deref().is_some_and(|handler| {
        verified.contains(&handler)
            || (handler.starts_with(APPIMAGE_DESKTOP_ID_PREFIX)
                && effective_entry_handles_urls(handler, &dirs))
    });
    if linux_is_sandbox() {
        // A sandboxed install cannot change the host default, and its exports
        // are not offered as a make-default target from inside the sandbox.
        OsInfo {
            current_handler,
            is_default: false,
            managed_by: "sandbox".to_string(),
            can_make_default: false,
        }
    } else if current_appimage().is_some() {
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
        let dir = user_applications_dir()?;
        let desktop_id = write_appimage_entry(&dir, &appimage, &schemes()?)?;
        let path = dir.join(&desktop_id);
        refresh_desktop_database(&dir);
        // Verify precedence: the effective file for this id (first existing
        // in XDG order) must be the file just written and must pass URLs.
        let dirs = linux_application_dirs();
        let effective = effective_desktop_path(&desktop_id, &dirs).ok_or_else(|| {
            format!(
                "The AppImage desktop entry {} was not written",
                path.display()
            )
        })?;
        if effective != path || !effective_entry_handles_urls(&desktop_id, &dirs) {
            return Err(format!(
                "Another desktop entry shadows {} in the applications search order",
                path.display()
            ));
        }
        return xdg_mime_set_default(&desktop_id, scheme);
    }
    let dirs = linux_application_dirs();
    let verified = verified_linux_desktop_ids(&dirs);
    let desktop_id = verified.first().copied().ok_or_else(|| {
        "No installed AeroFTP desktop entry that handles URLs was found; \
         install AeroFTP to make it the default handler"
            .to_string()
    })?;
    xdg_mime_set_default(desktop_id, scheme)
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

/// What the command already registered under the portable ProgID is, next
/// to the exact command of the running executable.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum PortableCommand {
    /// Nothing registered yet.
    Absent,
    /// The exact command of this executable.
    Current,
    /// The command a portable AeroFTP writes, for an executable that no
    /// longer exists (the folder was moved): stale, ours, and repaired in
    /// place.
    Relocated,
    /// Anything else, including the command of another portable copy whose
    /// executable is still there: left alone.
    Foreign,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn classify_portable_command(
    existing: Option<&str>,
    expected: &str,
    exe_exists: impl Fn(&str) -> bool,
) -> PortableCommand {
    let Some(existing) = existing.filter(|command| !command.is_empty()) else {
        return PortableCommand::Absent;
    };
    if existing == expected {
        return PortableCommand::Current;
    }
    let ours = existing
        .strip_prefix('"')
        .and_then(|rest| rest.split_once('"'))
        .is_some_and(|(exe, args)| {
            args == " --url-handler \"%1\""
                && !exe.is_empty()
                && exe.to_ascii_lowercase().ends_with(".exe")
                // A second portable copy that still runs from its own folder
                // shares the ProgID: its working command is not ours to
                // rewrite. Only a command whose executable is gone is stale.
                && !exe_exists(exe)
        });
    if ours {
        PortableCommand::Relocated
    } else {
        PortableCommand::Foreign
    }
}

/// True when the executable a registered portable command names is still
/// on disk.
#[cfg(windows)]
fn portable_exe_exists(exe: &str) -> bool {
    Path::new(exe).is_file()
}

/// True when the portable ProgID root holds data AeroFTP did not write: a
/// default value other than its own description, or a `URL Protocol` value
/// that is not the empty marker.
#[cfg_attr(not(windows), allow(dead_code))]
fn portable_root_is_foreign(default: Option<&str>, url_protocol: Option<&str>) -> bool {
    default.is_some_and(|value| !value.is_empty() && value != WINDOWS_PORTABLE_PROG_DESCRIPTION)
        || url_protocol.is_some_and(|value| !value.is_empty())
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

/// Whether a UserChoice ProgID is the one MSIX generated for this package:
/// its `Application\AppUserModelID` names the running package's family.
#[cfg(windows)]
fn windows_msix_prog_id_is_ours(prog: &str) -> bool {
    use winreg::enums::{HKEY_CLASSES_ROOT, KEY_READ};
    use winreg::RegKey;
    if !crate::windows_packaging::is_packaged() {
        return false;
    }
    let Some(family) = std::env::current_exe().ok().and_then(|exe| {
        exe.to_str()
            .and_then(package_full_name_from_exe)
            .and_then(package_family_name)
    }) else {
        return false;
    };
    RegKey::predef(HKEY_CLASSES_ROOT)
        .open_subkey_with_flags(format!(r"{prog}\Application"), KEY_READ)
        .and_then(|key| key.get_value::<String, _>("AppUserModelID"))
        .is_ok_and(|aumid| aumid_in_family(&aumid, &family))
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

/// The command registered under the portable ProgID, if any.
#[cfg(windows)]
fn windows_portable_registered_command() -> Option<String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(
            format!(r"Software\Classes\{WINDOWS_PORTABLE_PROG_ID}\shell\open\command"),
            KEY_READ,
        )
        .and_then(|key| key.get_value::<String, _>(""))
        .ok()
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
    let is_default = user_choice.as_ref().is_some_and(|prog| {
        if prog.eq_ignore_ascii_case(WINDOWS_PORTABLE_PROG_ID) && portable {
            // A portable folder that moved leaves the choice on a command
            // for the old executable: not the default until "Make default"
            // repairs the registration.
            windows_portable_expected_command().is_ok_and(|expected| {
                classify_portable_command(
                    windows_portable_registered_command().as_deref(),
                    &expected,
                    portable_exe_exists,
                ) == PortableCommand::Current
            })
        } else {
            windows_prog_id_is_ours(prog) || windows_msix_prog_id_is_ours(prog)
        }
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
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    use winreg::RegKey;
    // The exact command this executable registers. An existing command is
    // ours when it is this one, or the same command for an executable the
    // user moved (repaired in place); anything else is foreign and kept.
    let expected_command = windows_portable_expected_command()?;
    let catalog = schemes()?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let prog_key = format!(r"Software\Classes\{WINDOWS_PORTABLE_PROG_ID}");
    // Decline foreign data before writing: an existing portable ProgID
    // command that is not the exact quoted command of this executable, a
    // RegisteredApplications entry for AeroFTP Portable pointing elsewhere,
    // a foreign ApplicationName or ApplicationDescription at the portable
    // capability key, or a URLAssociations value for a catalog scheme naming
    // a ProgID that is not the portable ProgID.
    if let Ok(key) = hkcu.open_subkey_with_flags(&prog_key, KEY_READ) {
        let default = key.get_value::<String, _>("").ok();
        let url_protocol = key.get_value::<String, _>("URL Protocol").ok();
        if portable_root_is_foreign(default.as_deref(), url_protocol.as_deref()) {
            return Err(format!(
                "Refusing to overwrite the foreign {WINDOWS_PORTABLE_PROG_ID} registration"
            ));
        }
    }
    if classify_portable_command(
        windows_portable_registered_command().as_deref(),
        &expected_command,
        portable_exe_exists,
    ) == PortableCommand::Foreign
    {
        return Err(format!(
            "Refusing to overwrite the foreign {WINDOWS_PORTABLE_PROG_ID} registration"
        ));
    }
    if let Ok(key) = hkcu.open_subkey_with_flags(WINDOWS_REGISTERED_APPLICATIONS_KEY, KEY_READ) {
        if let Ok(existing) = key.get_value::<String, _>(WINDOWS_PORTABLE_APP_NAME) {
            if !existing.is_empty()
                && !existing.eq_ignore_ascii_case(WINDOWS_PORTABLE_CAPABILITIES_KEY)
            {
                return Err(
                    "Refusing to overwrite a foreign AeroFTP Portable RegisteredApplications entry"
                        .to_string(),
                );
            }
        }
    }
    if let Ok(key) = hkcu.open_subkey_with_flags(WINDOWS_PORTABLE_CAPABILITIES_KEY, KEY_READ) {
        if let Ok(existing) = key.get_value::<String, _>("ApplicationName") {
            if !existing.is_empty() && !existing.eq_ignore_ascii_case(WINDOWS_PORTABLE_APP_NAME) {
                return Err(format!(
                    "Refusing to overwrite the foreign ApplicationName at {WINDOWS_PORTABLE_CAPABILITIES_KEY}"
                ));
            }
        }
        if let Ok(existing) = key.get_value::<String, _>("ApplicationDescription") {
            if !existing.is_empty()
                && !existing.eq_ignore_ascii_case(WINDOWS_PORTABLE_APPLICATION_DESCRIPTION)
            {
                return Err(format!(
                    "Refusing to overwrite the foreign ApplicationDescription at {WINDOWS_PORTABLE_CAPABILITIES_KEY}"
                ));
            }
        }
    }
    let url_associations = format!(r"{WINDOWS_PORTABLE_CAPABILITIES_KEY}\URLAssociations");
    if let Ok(key) = hkcu.open_subkey_with_flags(&url_associations, KEY_READ) {
        for scheme in &catalog {
            if let Ok(existing) = key.get_value::<String, _>(scheme.as_str()) {
                if !existing.is_empty() && !existing.eq_ignore_ascii_case(WINDOWS_PORTABLE_PROG_ID)
                {
                    return Err(format!(
                        "Refusing to overwrite the foreign URL handler for {scheme}"
                    ));
                }
            }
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

    #[test]
    fn a_moved_portable_registration_is_ours_and_a_foreign_one_is_kept() {
        let expected = r#""D:\Tools\AeroFTP\AeroFTP.exe" --url-handler "%1""#;
        let gone = |_: &str| false;
        assert_eq!(
            classify_portable_command(None, expected, gone),
            PortableCommand::Absent
        );
        assert_eq!(
            classify_portable_command(Some(""), expected, gone),
            PortableCommand::Absent
        );
        assert_eq!(
            classify_portable_command(Some(expected), expected, gone),
            PortableCommand::Current
        );
        assert_eq!(
            classify_portable_command(
                Some(r#""E:\USB\AeroFTP\AeroFTP.exe" --url-handler "%1""#),
                expected,
                gone
            ),
            PortableCommand::Relocated
        );
        // A second portable copy that still runs keeps its registration:
        // the same command shape, but its executable is on disk.
        assert_eq!(
            classify_portable_command(
                Some(r#""E:\USB\AeroFTP\AeroFTP.exe" --url-handler "%1""#),
                expected,
                |exe: &str| exe == r"E:\USB\AeroFTP\AeroFTP.exe"
            ),
            PortableCommand::Foreign
        );
        for foreign in [
            r#""C:\Other\other.exe" "%1""#,
            r#"C:\Other\other.exe --url-handler "%1""#,
            r#""C:\Other\other.exe" --url-handler "%1" --evil"#,
            r#""C:\Other\run.bat" --url-handler "%1""#,
        ] {
            assert_eq!(
                classify_portable_command(Some(foreign), expected, gone),
                PortableCommand::Foreign,
                "{foreign}"
            );
        }
        // The ProgID root: our own description and the empty marker, or nothing.
        assert!(!portable_root_is_foreign(None, None));
        assert!(!portable_root_is_foreign(
            Some("AeroFTP URL Handler"),
            Some("")
        ));
        assert!(!portable_root_is_foreign(Some(""), None));
        assert!(portable_root_is_foreign(Some("Someone else"), None));
        assert!(portable_root_is_foreign(None, Some("x")));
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
            "Exec=aeroftp --url-handler %U"
        )));
        assert!(!desktop_entry_handles_urls(&main(
            "Exec=aeroftp --url-handler"
        )));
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
    fn each_appimage_writes_its_own_entry() {
        let apps = tempfile::tempdir().unwrap();
        let first = Path::new("/opt/a/AeroFTP.AppImage");
        let second = Path::new("/home/user/b/AeroFTP.AppImage");
        let schemes = schemes().unwrap();
        // FTP made default from the first copy, SFTP from the second: the
        // first entry still starts the first copy.
        let ftp_id = write_appimage_entry(apps.path(), first, &schemes).unwrap();
        let sftp_id = write_appimage_entry(apps.path(), second, &schemes).unwrap();
        assert_ne!(ftp_id, sftp_id);
        assert!(ftp_id.starts_with(APPIMAGE_DESKTOP_ID_PREFIX) && ftp_id.ends_with(".desktop"));
        let exec = |id: &str| {
            let content = std::fs::read_to_string(apps.path().join(id)).unwrap();
            desktop_main_value(&content, "Exec").unwrap().to_string()
        };
        assert_eq!(
            exec(&ftp_id),
            "\"/opt/a/AeroFTP.AppImage\" --desktop-open %U"
        );
        assert_eq!(
            exec(&sftp_id),
            "\"/home/user/b/AeroFTP.AppImage\" --desktop-open %U"
        );
        // The same copy keeps its id; a foreign file at that id is kept.
        assert_eq!(
            write_appimage_entry(apps.path(), first, &schemes).unwrap(),
            ftp_id
        );
        std::fs::write(
            apps.path().join(&ftp_id),
            "[Desktop Entry]\nName=Other\nExec=other %U\n",
        )
        .unwrap();
        assert!(write_appimage_entry(apps.path(), first, &schemes).is_err());
        assert!(exec(&ftp_id).starts_with("other"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn effective_desktop_file_is_the_first_existing_in_xdg_order() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let dirs = vec![first.path().to_path_buf(), second.path().to_path_buf()];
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
        assert!(!verified_linux_desktop_ids(&dirs).contains(&id));
        // Once the effective entry passes URLs, it verifies.
        std::fs::write(
            first.path().join(id),
            "[Desktop Entry]\nExec=aeroftp --desktop-open %U\n",
        )
        .unwrap();
        assert!(verified_linux_desktop_ids(&dirs).contains(&id));
        assert_eq!(effective_desktop_path("missing.desktop", &dirs), None);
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
