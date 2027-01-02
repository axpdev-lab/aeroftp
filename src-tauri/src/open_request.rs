// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Files handed to the app by the OS: "Open with AeroFTP", a double-click on
//! an associated format, `aeroftp <path>` from a shell, or a macOS open event.
//!
//! Every path is classified once here and parked in a queue the main window
//! drains with `take_open_requests` once it can act on it (vault boot done,
//! app unlocked). The `open-request` event only tells an already running
//! window to drain again. Before this queue, the first launch emitted the
//! path after a fixed 1.5 s sleep: a window still booting, or behind the lock
//! screen, had no listener yet and the file was silently dropped, so an
//! archive opened the browser only when the app was already running.
//!
//! Formats with a dedicated surface keep it (vault panel, keystore import,
//! profiles import, archive browser). Any other file opens in AeroFile on its
//! folder with the file selected, and the window previews it there (#347).

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};

/// Window event telling the main window that the queue has new entries.
pub const OPEN_REQUEST_EVENT: &str = "open-request";

/// A multi-selection opened at once arrives as one argument list; past this
/// the queue only means nobody is draining it, and the newest entries win.
const MAX_PENDING: usize = 256;

/// Process-wide, like [`EXTERNAL_PENDING`]: a test that delivers to or drains
/// either queue holds `test_env::lock()` from its setup to its last assertion.
static PENDING: Mutex<Vec<OpenRequest>> = Mutex::new(Vec::new());

/// OS-handler deliveries (`origin` [`LaunchOrigin::UrlHandler`]) sit in
/// their own queue, bounded so a burst of links cannot grow it without
/// end, with a link delivered again within [`EXTERNAL_DEDUP_WINDOW`]
/// dropped. It never trims [`PENDING`]: queued files stay protected from
/// external deliveries.
const MAX_EXTERNAL_PENDING: usize = 8;
const EXTERNAL_DEDUP_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

static EXTERNAL_PENDING: Mutex<Vec<(OpenRequest, std::time::Instant)>> = Mutex::new(Vec::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum OpenKind {
    /// `.aerovault` or `.aerozip`: the vault panel.
    Vault,
    /// `.aeroftp-keystore`: Settings, Backup tab, import.
    Keystore,
    /// `.aeroftp`: the server-profiles import.
    Profiles,
    /// A compressed archive the archive browser reads.
    Archive,
    /// Any other file, or a folder: AeroFile.
    #[default]
    Local,
    /// A remote server connection requested via URL (sftp://, scp://, ftp://, etc.).
    RemoteUrl,
    /// A saved profile requested by name via `--profile <NAME>`.
    Profile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OpenRequest {
    pub kind: OpenKind,
    /// Absolute path of the file or folder (or synthetic URL/profile URI).
    pub path: String,
    /// The folder AeroFile shows: the parent of a file, a folder itself.
    pub folder: String,
    /// The entry to select in `folder`; empty for a folder.
    pub name: String,
    pub is_dir: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    /// The saved-provider preset a launch URL resolves to (an S3 endpoint's
    /// vendor), so the app applies that preset's region and path style.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// Connection options a launch URL sets, in the app's spelling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<BTreeMap<String, serde_json::Value>>,
    /// The AWS credentials behind `launchSecret` include a session token,
    /// which every request carries as it is. Never the token itself.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub has_session_token: bool,
    /// A sign-in provider (OAuth and the like): `server` names the saved
    /// profile or account to open, and no secret is carried.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sign_in: bool,
    /// Where the request came from: the process command line (the default),
    /// the Connect to URL... dialog, or an OS URL handler.
    pub origin: LaunchOrigin,
}

/// The surface a launch request arrives through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum LaunchOrigin {
    /// `aeroftp <path-or-url>` and a second-instance handoff.
    #[default]
    CommandLine,
    /// The Connect to URL... dialog (`open_launch_url` / `parse_launch_url`).
    ConnectDialog,
    /// An OS URL handler: `--url-handler URL`, a desktop entry's `%U` link,
    /// a macOS open event. These sit in their own bounded queue and never
    /// resolve ambient secrets (see [`external_url`]).
    UrlHandler,
}

/// The surface for a file name. Matching is case-insensitive, and `.aeroftp`
/// does not match `.aeroftp-keystore` because the whole suffix is compared.
pub fn kind_for_file_name(name: &str) -> OpenKind {
    let lower = name.to_lowercase();
    if lower.ends_with(".aerovault") || lower.ends_with(".aerozip") {
        OpenKind::Vault
    } else if lower.ends_with(".aeroftp-keystore") {
        OpenKind::Keystore
    } else if lower.ends_with(".aeroftp") {
        OpenKind::Profiles
    } else if [
        ".zip", ".7z", ".rar", ".tar", ".tgz", ".tar.gz", ".tar.xz", ".tar.bz2",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
    {
        OpenKind::Archive
    } else {
        OpenKind::Local
    }
}

/// `\\?\C:\x` is how `canonicalize` spells `C:\x` on Windows. The path bar,
/// tabs and breadcrumbs would show the prefix, so it is removed from a drive
/// path and from a share (`\\?\UNC\host\share` becomes `\\host\share`).
/// Every consumer of the result is a Rust command, and the standard library
/// adds the prefix back on its own for a path past `MAX_PATH`, so a long path
/// keeps working. Any other verbatim form (`\\?\Volume{...}\`,
/// `\\?\GLOBALROOT\...`) has no plain spelling and is kept whole.
fn without_verbatim_prefix(path: &Path) -> PathBuf {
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

/// Whether `raw` starts with a launch URL scheme (`launch_url::LAUNCH_SCHEMES`,
/// the table the CLI reads too).
pub fn is_remote_url(raw: &str) -> bool {
    crate::launch_url::is_launch_url(raw)
}

/// The connection options a launch URL sets, in the spelling the app's
/// connection params use (`ProviderOptions`): one field, `bucket`, carries
/// the S3 and B2 bucket, the Azure container, the kDrive id, the Cloudinary
/// cloud name and the Dosya workspace, as the connection form stores them.
fn frontend_options(
    target: &crate::launch_url::LaunchTarget,
) -> BTreeMap<String, serde_json::Value> {
    let mut options = BTreeMap::new();
    let mut fields = target.options.clone();
    fields.extend(target.host_options());
    for (key, value) in fields {
        let (name, value) = match key.as_str() {
            "bucket" | "container" | "drive_id" | "cloud_name" | "workspace" => {
                ("bucket", serde_json::Value::String(value))
            }
            "region" => ("region", serde_json::Value::String(value)),
            "endpoint" => ("endpoint", serde_json::Value::String(value)),
            "path_style" => ("pathStyle", serde_json::Value::Bool(value == "true")),
            "tls_mode" => ("tlsMode", serde_json::Value::String(value)),
            "branch" => ("githubBranch", serde_json::Value::String(value)),
            _ => continue,
        };
        options.insert(name.to_string(), value);
    }
    if target.token() == "sftp" {
        options.insert(
            "allowScpFallback".to_string(),
            serde_json::Value::Bool(true),
        );
    }
    // A WebDAV URL that names its transport keeps it: left to the `auto`
    // rule, an `https://` link on a local host or another port than 443
    // could fall back to plain HTTP and send its password in the clear.
    if target.token() == "webdav" {
        let transport = match target.scheme.scheme {
            "https" | "webdavs" | "davs" => Some("https"),
            "http" | "dav" => Some("http"),
            _ => None,
        };
        if let Some(transport) = transport {
            options.insert(
                "webdavScheme".to_string(),
                serde_json::Value::String(transport.to_string()),
            );
        }
    }
    options
}

/// The [`secret_destination`](crate::launch_url::launch_secret::secret_destination)
/// of the connection a launch request describes, built through the same
/// `to_provider_config` the connect runs, from the fields the webview passes
/// back unchanged (the port the way it fills an absent one: the protocol's).
pub(crate) fn launch_destination(
    protocol: &str,
    server: &str,
    port: u16,
    username: &str,
    provider_id: Option<&str>,
    options: &BTreeMap<String, serde_json::Value>,
) -> Result<String, String> {
    let text = |key: &str| options.get(key).and_then(serde_json::Value::as_str);
    let params: crate::provider_commands::ProviderConnectionParams =
        serde_json::from_value(serde_json::json!({
            "protocol": protocol,
            "server": server,
            "port": port,
            "username": username,
            "password": "",
            "provider_id": provider_id,
            "bucket": text("bucket"),
            "region": text("region"),
            "endpoint": text("endpoint"),
            "path_style": options.get("pathStyle").and_then(serde_json::Value::as_bool),
            // The transport and the TLS checks travel with the destination:
            // a webdavs handle must not bind to a cleartext http connect, and
            // a connection that turns certificate checks off is refused.
            "tls_mode": text("webdavScheme"),
            "verify_cert": options.get("verifyCert").and_then(serde_json::Value::as_bool),
            "allow_cleartext_endpoint": options
                .get("allowCleartextEndpoint")
                .and_then(serde_json::Value::as_bool),
            "allow_cleartext_storage": options
                .get("allowCleartextStorage")
                .and_then(serde_json::Value::as_bool),
            "allow_cleartext_auth": options
                .get("allowCleartextAuth")
                .and_then(serde_json::Value::as_bool),
        }))
        .map_err(|err| err.to_string())?;
    crate::launch_url::launch_secret::secret_destination(&params.to_provider_config()?)
}

/// The port a launch URL dials: its own, else the protocol's (the manifest),
/// with plain WebDAV on 80 and FTPS of the `ftps` scheme on 990.
fn default_port(target: &crate::launch_url::LaunchTarget) -> u16 {
    match target.scheme.scheme {
        "webdav" | "http" | "dav" => 80,
        "webdavs" | "https" | "davs" => 443,
        _ => crate::connection_manifest::connection_spec(target.token())
            .map_or(443, |spec| spec.default_port),
    }
}

/// Read a launch URL into an OpenRequest. A sign-in provider's request names
/// only the account (`server`, possibly empty) and the folder: the app opens
/// it through a saved, authorized profile, never through the URL.
pub fn parse_remote_url(raw: &str) -> Option<OpenRequest> {
    let target = crate::launch_url::parse(raw).ok()?;
    let protocol = target.token();
    let account = target.scheme.auth == crate::launch_url::LaunchAuth::Account;

    let (initial_path, folder, name, is_dir) = split_remote_path(&target.path);
    // A link that names no folder (`sftp://host`, `dropbox://work`) carries
    // none: the app keeps an open tab where it is and a fresh connect opens
    // the profile's start folder. `dropbox://work/` names the root.
    let initial_path = target.path_given.then_some(initial_path);
    if account {
        return Some(OpenRequest {
            kind: OpenKind::RemoteUrl,
            path: crate::launch_url::redact(raw),
            folder,
            name,
            is_dir,
            protocol: Some(protocol.to_string()),
            server: Some(target.host.clone()),
            initial_path,
            sign_in: true,
            ..Default::default()
        });
    }

    let (server, branch) = match protocol {
        "github" => crate::launch_url::github_repository(&target).ok()?,
        "gitlab" => crate::launch_url::gitlab_project(&target).ok()?,
        _ => (target.connection_host(), None),
    };
    let username = target.connection_username();
    let username = if username.is_empty() && matches!(protocol, "ftp" | "ftps") {
        "anonymous".to_string()
    } else {
        username
    };
    let mut options = frontend_options(&target);
    let mut pending_secret = None;
    // A password spelled in the URL itself never enters the request the
    // webview reads either: like an environment or AWS-chain secret it gets
    // a handle bound to this connection, held in Rust
    // (`launch_url::launch_secret`), and provider_connect reads it again
    // there.
    let mut pending_inline: Option<String> = None;
    let mut has_session_token = false;
    let (username, password, provider_id) = if protocol == "s3" {
        let credentials = target.s3_credentials();
        if let Some(region) = credentials.region {
            options.insert("region".to_string(), serde_json::Value::String(region));
        }
        // A secret from the AWS tools' chain (`AWS_*`, `~/.aws`) or from
        // AEROFTP_PASSWORD never enters the request the webview reads: it
        // carries a handle bound to this connection, and provider_connect
        // reads the secret again in Rust (`launch_url::launch_secret`). The
        // URL's own secret access key gets the same treatment.
        use crate::launch_url::aws::CredentialSource;
        use crate::launch_url::launch_secret::Provenance;
        has_session_token = credentials.session_token.is_some();
        let provenance = match credentials.secret_source {
            Some(source) if source.is_aws_chain() => Some(Provenance::AwsChain {
                access_key_id: credentials.access_key_id.clone(),
                key_from_url: credentials.key_from_url,
            }),
            Some(CredentialSource::AeroftpEnv) => Some(Provenance::Env("AEROFTP_PASSWORD")),
            _ => None,
        };
        let password = match provenance {
            Some(provenance) => {
                pending_secret = Some(provenance);
                None
            }
            None => {
                let from_url = credentials.secret_access_key;
                if from_url.is_some() {
                    pending_inline = from_url;
                }
                None
            }
        };
        (
            credentials.access_key_id,
            password,
            Some(target.s3_provider_id().to_string()),
        )
    } else {
        // The environment first, then the URL, as the CLI reads them
        // (docs/CLI-GUIDE.md ranks the URL password last). Neither travels
        // in the request the webview reads: an environment secret gets an
        // Env handle like the AWS chain, a URL password an Inline one.
        if let Some(var) = target.env_secret_var() {
            pending_secret = Some(crate::launch_url::launch_secret::Provenance::Env(var));
        } else if let Some(url) = target
            .url_secret
            .clone()
            .filter(|secret| !secret.is_empty())
        {
            pending_inline = Some(url);
        }
        (username, None, None)
    };
    if let Some(branch) = branch {
        options.insert(
            "githubBranch".to_string(),
            serde_json::Value::String(branch),
        );
    }
    // The handle binds the secret to the address the link's own connection
    // reaches. A link whose connection cannot be described binds none: the
    // connect then asks, or fails on the same missing field.
    // An S3 link's own endpoint carries its port (or none): the host's port,
    // or the default one, is not added to it.
    let port =
        (!target.endpoint_given()).then(|| target.port.unwrap_or_else(|| default_port(&target)));
    if let Some(provenance) = pending_secret {
        // The port the request carries, an absent one filled the way the
        // webview fills it: the binding then sees the address the connect
        // reaches, not the link host's port beside an endpoint of its own.
        match launch_destination(
            protocol,
            &server,
            port.unwrap_or_else(|| default_port(&target)),
            &username,
            provider_id.as_deref(),
            &options,
        ) {
            Ok(destination) => {
                options.insert(
                    "launchSecret".to_string(),
                    serde_json::Value::String(crate::launch_url::launch_secret::register(
                        protocol,
                        &destination,
                        provenance,
                    )),
                );
            }
            Err(err) => tracing::debug!("launch secret not bound: {err}"),
        }
    }
    if let Some(secret) = pending_inline {
        // The URL's own password is bound the same way: the request carries
        // only the handle, and the cleartext stays in this process.
        match launch_destination(
            protocol,
            &server,
            port.unwrap_or_else(|| default_port(&target)),
            &username,
            provider_id.as_deref(),
            &options,
        ) {
            Ok(destination) => {
                options
                    .entry("launchSecret".to_string())
                    .or_insert_with(|| {
                        serde_json::Value::String(crate::launch_url::launch_secret::register(
                            protocol,
                            &destination,
                            crate::launch_url::launch_secret::Provenance::Inline(secret),
                        ))
                    });
            }
            Err(err) => tracing::debug!("inline launch secret not bound: {err}"),
        }
    }
    // A repository URL names no folder: its path is the repository.
    let (initial_path, folder, name, is_dir) = if matches!(protocol, "github" | "gitlab") {
        (None, "/".to_string(), String::new(), true)
    } else {
        (initial_path, folder, name, is_dir)
    };

    Some(OpenRequest {
        kind: OpenKind::RemoteUrl,
        path: crate::launch_url::redact(raw),
        folder,
        name,
        is_dir,
        protocol: Some(protocol.to_string()),
        server: Some(server),
        port,
        username: (!username.is_empty()).then_some(username),
        password,
        initial_path,
        profile_name: None,
        provider_id,
        options: (!options.is_empty()).then_some(options),
        has_session_token,
        sign_in: false,
        origin: LaunchOrigin::CommandLine,
    })
}

/// Read an OS-handler URL into an OpenRequest: `--url-handler URL`, a
/// desktop entry's `%U` link, a macOS open event. Only a scheme the
/// installer catalog lists and the user left enabled is taken, checked on
/// the scheme as written, before the alias table resolves it (`dav` gates
/// on `dav`, not on `webdav`); anything else fails closed to `None`.
///
/// The external route never resolves ambient secrets: no environment
/// variable, no AWS chain, and no password written in the URL, so no
/// `launchSecret` handle either. The URL's own user name still names the
/// account (an access key id in the link is a user name, not a secret),
/// and the request's `path` is the redacted URL, so neither the webview nor
/// a log line ever sees a secret.
pub fn external_url(raw: &str) -> Option<OpenRequest> {
    let (scheme, _) = raw.split_once("://")?;
    if !crate::url_handlers::enabled(scheme) {
        return None;
    }
    let target = crate::launch_url::parse(raw).ok()?;
    if target.scheme.auth != crate::launch_url::LaunchAuth::Server {
        return None;
    }
    let protocol = target.token();
    let (initial_path, folder, name, is_dir) = split_remote_path(&target.path);
    let initial_path = target.path_given.then_some(initial_path);
    // The URL's own user name only: the environment and the AWS files are
    // never read here, so an external S3 link gets no access key from them.
    let username = if target.username.is_empty() && matches!(protocol, "ftp" | "ftps") {
        "anonymous".to_string()
    } else {
        target.username.clone()
    };
    let port =
        (!target.endpoint_given()).then(|| target.port.unwrap_or_else(|| default_port(&target)));
    let mut options = frontend_options(&target);
    // Without an explicit `region=`, the region a known S3 host spells
    // (`s3.eu-central-2.wasabisys.com`, `s3.eu-west-1.amazonaws.com`) is the
    // one the request signs with; it comes from the host, never from the AWS
    // chain. An explicit region is kept as written, so a link whose host and
    // region disagree stays visibly contradictory and the app reuses no saved
    // profile for it (`savedProfileMatchesLaunch`).
    if protocol == "s3" && !options.contains_key("region") {
        if let Some(region) = target.s3_endpoint_region() {
            options.insert("region".to_string(), serde_json::Value::String(region));
        }
    }
    Some(OpenRequest {
        kind: OpenKind::RemoteUrl,
        path: crate::launch_url::redact(raw),
        folder,
        name,
        is_dir,
        protocol: Some(protocol.to_string()),
        server: Some(target.host.clone()),
        port,
        username: (!username.is_empty()).then_some(username),
        password: None,
        initial_path,
        provider_id: (protocol == "s3").then(|| target.s3_provider_id().to_string()),
        options: (!options.is_empty()).then_some(options),
        origin: LaunchOrigin::UrlHandler,
        ..Default::default()
    })
}

/// The folder a remote path opens on, and the file to select in it.
fn split_remote_path(decoded_path: &str) -> (String, String, String, bool) {
    if decoded_path.is_empty() || decoded_path == "/" {
        ("/".to_string(), "/".to_string(), String::new(), true)
    } else if decoded_path.ends_with('/') {
        (
            decoded_path.to_string(),
            decoded_path.to_string(),
            String::new(),
            true,
        )
    } else {
        let path_buf = Path::new(decoded_path);
        let file_name = path_buf
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let parent = path_buf
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "/".to_string());
        (parent.clone(), parent, file_name, false)
    }
}

/// The local path an argument names. The Linux packages launch
/// `/usr/bin/aeroftp %U` (the same entry handles `ftp://` links), so a file
/// manager passes `file:///home/me/a%20b.zip` rather than a path: since the
/// dispatcher layout of May 2026 (366d208e5, `%f` became `%U`) every "Open
/// with" from a deb, rpm or AppImage was dropped here. Other URLs are not
/// files and yield `None`; a Windows drive path (`C:\x`) parses as a URL with
/// the scheme `c`, so only the `file` scheme is read as one.
///
/// A relative path is joined to `cwd`, the folder the launching process ran
/// in: a second instance hands its arguments to the running one, whose own
/// folder may differ (`aeroftp ./photo.png` from a shell).
fn local_path(raw: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if raw
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file://"))
    {
        return url::Url::parse(raw).ok()?.to_file_path().ok();
    }
    let path = PathBuf::from(raw);
    Some(match cwd {
        Some(cwd) if path.is_relative() => cwd.join(path),
        _ => path,
    })
}

/// Validate `raw` as a launch URL and read it into the OpenRequest a
/// second-instance launch carries, so the GUI's Connect to URL... dialog and
/// `aeroftp <url>` share one parser and one tab-reuse dispatch. The parse
/// error is returned unchanged: it names the problem without repeating any
/// secret the URL holds, and the raw URL itself is never logged here.
///
/// `password` is the dialog's masked Password field. Like a URL's own
/// password it never travels in the returned request: it is bound to an
/// opaque handle in `options.launchSecret` (`launch_url::launch_secret`),
/// which the connect resolves in this process. Both an inline URL password
/// and a masked one together are refused, with an error that repeats neither
/// secret.
pub fn launch_url_request(raw: &str, password: Option<&str>) -> Result<OpenRequest, String> {
    let target = crate::launch_url::parse(raw)?;
    let mut request = parse_remote_url(raw)
        .ok_or_else(|| "The URL cannot be opened as a connection".to_string())?;
    let inline = target.url_secret.as_deref().filter(|s| !s.is_empty());
    // A sign-in (OAuth/account) URL opens through a saved, authorized profile
    // and never takes a password: the dialog's masked field is dropped here,
    // so no secret travels with such a link.
    let masked = password
        .filter(|p| !p.is_empty())
        .filter(|_| !request.sign_in);
    match (inline, masked) {
        (Some(_), Some(_)) => {
            return Err(
                "The URL already carries a password: use either the URL or the Password field, not both"
                    .to_string(),
            )
        }
        (_, Some(p)) => {
            // Bind the masked field to a handle like a URL password: the
            // response of `parse_launch_url` and the queued request carry
            // no cleartext secret over IPC.
            let protocol = request.protocol.clone().unwrap_or_default();
            let server = request.server.clone().unwrap_or_default();
            let username = request.username.clone().unwrap_or_default();
            let port = request
                .port
                .unwrap_or_else(|| default_port(&target));
            let token = crate::launch_url::launch_scheme(&protocol)
                .map(|scheme| scheme.token)
                .ok_or_else(|| format!("Unsupported URL scheme {protocol:?}"))?;
            let options = request.options.get_or_insert_with(BTreeMap::new);
            let destination = launch_destination(
                &protocol,
                &server,
                port,
                &username,
                request.provider_id.as_deref(),
                options,
            )
            .map_err(|err| format!("The URL's connection cannot be bound for a secret: {err}"))?;
            options.insert(
                "launchSecret".to_string(),
                serde_json::Value::String(crate::launch_url::launch_secret::register(
                    token,
                    &destination,
                    crate::launch_url::launch_secret::Provenance::Inline(p.to_string()),
                )),
            );
            request.password = None;
            // A token of the AWS tools belongs to the secret just replaced.
            request.has_session_token = false;
        }
        _ => {}
    }
    // The dialog's own surface, not the command line the parser shared.
    request.origin = LaunchOrigin::ConnectDialog;
    Ok(request)
}

/// Classify one argument, a relative path read against `cwd` (the current
/// folder when `None`). `None` for a flag, a URL, or anything that is not an
/// existing regular file or folder once symlinks are resolved.
pub fn classify(raw: &str, cwd: Option<&Path>) -> Option<OpenRequest> {
    if raw.is_empty() {
        return None;
    }
    if is_remote_url(raw) {
        return parse_remote_url(raw);
    }
    if raw.starts_with("--") {
        return None;
    }
    let canonical = without_verbatim_prefix(&std::fs::canonicalize(local_path(raw, cwd)?).ok()?);
    let meta = std::fs::metadata(&canonical).ok()?;
    let path = canonical.to_string_lossy().to_string();
    if meta.is_dir() {
        return Some(OpenRequest {
            kind: OpenKind::Local,
            folder: path.clone(),
            path,
            name: String::new(),
            is_dir: true,
            ..Default::default()
        });
    }
    if !meta.is_file() {
        return None;
    }
    let name = canonical.file_name()?.to_string_lossy().to_string();
    let folder = canonical.parent()?.to_string_lossy().to_string();
    Some(OpenRequest {
        kind: kind_for_file_name(&name),
        path,
        folder,
        name,
        is_dir: false,
        ..Default::default()
    })
}

/// The app's own options that take a value in the next argument. The value
/// is the app's, never a file the user chose: the Windows portable updater
/// of 4.2.4 relaunches with `--post-update-cleanup <old exe>`, and that old
/// exe still exists while the new one starts, so read as a path it opened
/// its folder in AeroFile. An extract verb whose target is not a file falls
/// through to here too.
const INTERNAL_OPTIONS_WITH_VALUE: &[&str] =
    &["--post-update-cleanup", "--extract-here", "--extract-to"];

/// Every openable path among the process arguments (`argv[0]` skipped), in
/// order: `%U` passes one argument per file of a multi-selection. The
/// extract verbs are handled before this; the app's own options are skipped
/// with their value.
///
/// The OS handler forms are strict: `--url-handler URL` takes exactly one
/// URL and any extra argv fails closed (opens nothing), and
/// `--desktop-open` takes the rest of the arguments as desktop-entry
/// targets: local files through the normal classification, a legacy URL
/// through the external route ([`external_url`]) only. Neither form ever
/// honors `--profile` or any other flag. Either flag anywhere but first
/// fails the whole argv closed, as main.rs does before startup.
pub fn from_argv<S: AsRef<str>>(argv: &[S], cwd: Option<&Path>) -> Vec<OpenRequest> {
    if argv.iter().skip(2).any(|arg| is_handler_flag(arg.as_ref())) {
        return Vec::new();
    }
    let mut requests = Vec::new();
    let mut args = argv.iter().skip(1).map(AsRef::as_ref);
    while let Some(arg) = args.next() {
        if arg == "--url-handler" {
            // The OS handler command is `--url-handler URL` and nothing
            // else; main.rs already exits on a malformed form, this is the
            // same rule again where the queue is built.
            let rest: Vec<&str> = args.collect();
            return match rest.as_slice() {
                [url] => external_url(url).into_iter().collect(),
                _ => Vec::new(),
            };
        }
        if arg == "--desktop-open" {
            for target in args.by_ref() {
                if is_remote_url(target) {
                    requests.extend(external_url(target));
                } else {
                    requests.extend(classify(target, cwd));
                }
            }
            break;
        }
        if arg == "--profile" {
            if let Some(name) = args.next() {
                if !name.is_empty() {
                    requests.push(OpenRequest {
                        kind: OpenKind::Profile,
                        path: format!("profile://{name}"),
                        folder: String::new(),
                        name: name.to_string(),
                        is_dir: false,
                        profile_name: Some(name.to_string()),
                        ..Default::default()
                    });
                }
            }
            continue;
        } else if let Some(name) = arg.strip_prefix("--profile=") {
            if !name.is_empty() {
                requests.push(OpenRequest {
                    kind: OpenKind::Profile,
                    path: format!("profile://{name}"),
                    folder: String::new(),
                    name: name.to_string(),
                    is_dir: false,
                    profile_name: Some(name.to_string()),
                    ..Default::default()
                });
            }
            continue;
        }
        if INTERNAL_OPTIONS_WITH_VALUE.contains(&arg) {
            args.next();
            continue;
        }
        requests.extend(classify(arg, cwd));
    }
    requests
}

/// `--url-handler` or `--desktop-open`, alone or in its `=` spelling.
fn is_handler_flag(arg: &str) -> bool {
    ["--url-handler", "--desktop-open"]
        .iter()
        .any(|flag| arg == *flag || arg.strip_prefix(flag).is_some_and(|r| r.starts_with('=')))
}

/// Whether `argv` is an OS handler launch: one of the handler flags among its
/// arguments (`argv[0]` skipped), well formed or not. Such a launch exists
/// only to open what it names, so when [`from_argv`] accepts nothing from it
/// the running app is left as it is.
pub fn is_handler_launch<S: AsRef<str>>(argv: &[S]) -> bool {
    argv.iter().skip(1).any(|arg| is_handler_flag(arg.as_ref()))
}

/// Add one delivery to the queue. The bound trims only what was already
/// waiting: every file of the delivery just made is kept, even past
/// MAX_PENDING (a command line bounds it anyway).
fn enqueue(pending: &mut Vec<OpenRequest>, batch: Vec<OpenRequest>) {
    let keep_waiting = MAX_PENDING.saturating_sub(batch.len());
    let dropped = pending.len().saturating_sub(keep_waiting);
    pending.drain(..dropped);
    pending.extend(batch);
}

/// Add one OS-handler delivery to the external queue: a request whose
/// redacted path is already queued within the dedup window is dropped, and
/// the bound keeps only the newest [`MAX_EXTERNAL_PENDING`] entries.
fn enqueue_external(
    pending: &mut Vec<(OpenRequest, std::time::Instant)>,
    batch: Vec<OpenRequest>,
    now: std::time::Instant,
) {
    for request in batch {
        let duplicate = pending.iter().any(|(queued, at)| {
            queued.path == request.path && now.duration_since(*at) < EXTERNAL_DEDUP_WINDOW
        });
        if !duplicate {
            pending.push((request, now));
        }
    }
    let overflow = pending.len().saturating_sub(MAX_EXTERNAL_PENDING);
    pending.drain(..overflow);
}

/// Split a delivery into the external queue's entries and the normal
/// queue's: every file and command-line request stays in the normal queue,
/// whatever the external half holds.
fn partition_external(requests: Vec<OpenRequest>) -> (Vec<OpenRequest>, Vec<OpenRequest>) {
    requests
        .into_iter()
        .partition(|request| request.origin == LaunchOrigin::UrlHandler)
}

/// Queue requests and tell the main window once, which drains them now if
/// it is ready, or at the end of its boot or unlock otherwise.
pub fn deliver<R: tauri::Runtime>(app: &AppHandle<R>, requests: Vec<OpenRequest>) {
    if requests.is_empty() {
        return;
    }
    for request in &requests {
        let shown = match request.kind {
            OpenKind::RemoteUrl => crate::launch_url::redact(&request.path),
            OpenKind::Profile => request
                .profile_name
                .as_deref()
                .unwrap_or(&request.name)
                .to_string(),
            _ => Path::new(&request.path)
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default(),
        };
        log::info!("OS open request: {:?} ({shown})", request.kind);
    }
    let (external, normal) = partition_external(requests);
    if !normal.is_empty() {
        enqueue(
            &mut PENDING.lock().unwrap_or_else(|e| e.into_inner()),
            normal,
        );
    }
    if !external.is_empty() {
        enqueue_external(
            &mut EXTERNAL_PENDING.lock().unwrap_or_else(|e| e.into_inner()),
            external,
            std::time::Instant::now(),
        );
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.emit(OPEN_REQUEST_EVENT, ());
    }
}

/// Set when a raise found no main window yet: the boot that builds it shows
/// it then (see [`take_deferred_raise`]).
static RAISE_DEFERRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Bring the main window forward for a file opened while the app runs,
/// including from the tray: what the file opens must be visible. Window
/// calls go through Tauri's main-thread message path, so this is safe from
/// the single-instance D-Bus thread. Before the main window exists (a launch
/// handled during the startup, or one that boots the window on demand) the
/// raise is kept, and the boot that builds the window shows it even where
/// the startup would keep it hidden.
pub fn raise_main_window<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    } else {
        RAISE_DEFERRED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Takes the raise a launch asked for before the main window existed: true
/// once per such raise.
pub fn take_deferred_raise() -> bool {
    RAISE_DEFERRED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// Drain the queue. Called by the main window when it can act on the
/// entries; each entry is returned exactly once. Normal entries come
/// first, then the OS-handler deliveries of the external queue.
#[tauri::command]
pub async fn take_open_requests() -> Vec<OpenRequest> {
    let mut taken = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|e| e.into_inner()));
    let mut external = EXTERNAL_PENDING.lock().unwrap_or_else(|e| e.into_inner());
    taken.extend(external.drain(..).map(|(request, _)| request));
    taken
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedicated_formats_keep_their_surface_and_the_rest_goes_to_aerofile() {
        assert_eq!(kind_for_file_name("a.aerovault"), OpenKind::Vault);
        assert_eq!(kind_for_file_name("a.AEROZIP"), OpenKind::Vault);
        assert_eq!(kind_for_file_name("a.aeroftp-keystore"), OpenKind::Keystore);
        assert_eq!(kind_for_file_name("a.aeroftp"), OpenKind::Profiles);
        for name in [
            "a.zip",
            "a.7z",
            "a.RAR",
            "a.tar",
            "a.tgz",
            "a.tar.gz",
            "a.tar.xz",
            "a.tar.bz2",
        ] {
            assert_eq!(kind_for_file_name(name), OpenKind::Archive, "{name}");
        }
        // A lone .gz is not a tar the browser can list; AeroFile shows it.
        for name in [
            "photo.png",
            "notes.txt",
            "a.gz",
            "a.aeroftp-script",
            "aeroftp",
        ] {
            assert_eq!(kind_for_file_name(name), OpenKind::Local, "{name}");
        }
    }

    #[test]
    fn a_file_opens_on_its_folder_with_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("photo one.png");
        std::fs::write(&file, b"x").unwrap();
        let request = classify(file.to_str().unwrap(), None).unwrap();
        let folder = without_verbatim_prefix(&std::fs::canonicalize(dir.path()).unwrap());
        assert_eq!(request.kind, OpenKind::Local);
        assert_eq!(request.name, "photo one.png");
        assert_eq!(request.folder, folder.to_string_lossy());
        assert_eq!(Path::new(&request.path), folder.join("photo one.png"));
        assert!(!request.is_dir);
    }

    #[test]
    fn a_folder_opens_on_itself_and_flags_urls_and_missing_paths_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let request = classify(dir.path().to_str().unwrap(), None).unwrap();
        assert!(request.is_dir);
        assert_eq!(request.folder, request.path);
        assert!(request.name.is_empty());
        let missing = dir.path().join("missing.png");
        let argv = [
            "aeroftp",
            "--autostart",
            "gopher://host/path",
            missing.to_str().unwrap(),
        ];
        assert!(from_argv(&argv, None).is_empty());
    }

    /// Audit 4.2.5 C01: after a Windows portable update from 4.2.4 the new
    /// exe starts as `AeroFTP.exe --post-update-cleanup <old exe>`, and the
    /// old exe still exists. Its path is the updater's, not a file to open:
    /// no request for it, cold start or second instance (both read argv
    /// through here), while a file the user passes still opens. The same
    /// for an extract verb whose value fell through.
    #[test]
    fn the_apps_own_options_and_their_values_open_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let old_exe = dir.path().join("AeroFTP.exe.old");
        let user_file = dir.path().join("notes.txt");
        std::fs::write(&old_exe, b"MZ").unwrap();
        std::fs::write(&user_file, b"x").unwrap();
        let old = old_exe.to_string_lossy().to_string();
        let user = user_file.to_string_lossy().to_string();
        for flag in ["--post-update-cleanup", "--extract-here", "--extract-to"] {
            let argv = ["AeroFTP.exe", flag, old.as_str()];
            assert!(from_argv(&argv, None).is_empty(), "{flag}");
            // Relative to the launching folder, as a second instance hands it.
            let argv = ["AeroFTP.exe", flag, "AeroFTP.exe.old"];
            assert!(
                from_argv(&argv, Some(dir.path())).is_empty(),
                "{flag} relative"
            );
            let argv = ["AeroFTP.exe", flag, old.as_str(), user.as_str()];
            let names: Vec<String> = from_argv(&argv, None).into_iter().map(|r| r.name).collect();
            assert_eq!(names, ["notes.txt"], "{flag}");
        }
        // A file before the option still opens.
        let argv = [
            "AeroFTP.exe",
            user.as_str(),
            "--post-update-cleanup",
            old.as_str(),
        ];
        assert_eq!(from_argv(&argv, None).len(), 1);
    }

    #[test]
    fn every_file_of_a_multi_selection_is_kept_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.zip");
        let image = dir.path().join("b.png");
        std::fs::write(&archive, b"x").unwrap();
        std::fs::write(&image, b"x").unwrap();
        let argv = [
            "aeroftp".to_string(),
            "--autostart".to_string(),
            archive.to_string_lossy().to_string(),
            image.to_string_lossy().to_string(),
        ];
        let kinds: Vec<_> = from_argv(&argv, None).into_iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [OpenKind::Archive, OpenKind::Local]);
    }

    #[test]
    fn a_relative_path_is_read_against_the_launching_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub").join("photo.png"), b"x").unwrap();
        // The running instance's own folder does not hold the file; the
        // second instance's does.
        let request = classify("sub/photo.png", Some(dir.path())).unwrap();
        assert_eq!(request.name, "photo.png");
        assert_eq!(classify("sub/photo.png", Some(Path::new("/"))), None);
        // An absolute path ignores the launching folder.
        let absolute = dir.path().join("sub").join("photo.png");
        assert_eq!(
            classify(absolute.to_str().unwrap(), Some(Path::new("/"))).unwrap(),
            request
        );
    }

    #[test]
    fn a_file_uri_from_the_desktop_entry_is_read_as_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a b.zip");
        std::fs::write(&file, b"x").unwrap();
        let uri = url::Url::from_file_path(&file).unwrap().to_string();
        assert!(uri.contains("a%20b.zip"), "{uri}");
        let request = classify(&uri, None).unwrap();
        assert_eq!(request.kind, OpenKind::Archive);
        assert_eq!(request.name, "a b.zip");
        // What the 4.2.x packages really pass: argv[0], then the URI.
        assert_eq!(from_argv(&["aeroftp".to_string(), uri], None), [request]);
        assert_eq!(
            local_path("sftp://host/a.zip", None),
            Some(PathBuf::from("sftp://host/a.zip"))
        );
        assert_eq!(classify("gopher://host/a.zip", None), None);
        assert_eq!(
            classify("sftp://host/a.zip", None).unwrap().kind,
            OpenKind::RemoteUrl
        );
        // A multi-byte start must not split a character while probing.
        assert_eq!(classify("èèèè.png", None), None);
    }

    #[test]
    fn the_verbatim_prefix_is_removed() {
        assert_eq!(
            without_verbatim_prefix(Path::new(r"\\?\C:\Users\a")),
            PathBuf::from(r"C:\Users\a")
        );
        assert_eq!(
            without_verbatim_prefix(Path::new(r"\\?\UNC\host\share\a")),
            PathBuf::from(r"\\host\share\a")
        );
        assert_eq!(
            without_verbatim_prefix(Path::new("/home/a")),
            PathBuf::from("/home/a")
        );
        // No plain spelling exists for these: stripping would break them.
        for kept in [
            r"\\?\Volume{0b1e2c3d-0000-0000-0000-100000000000}\a",
            r"\\?\GLOBALROOT\Device\HarddiskVolume2\a",
            r"\\?\C:",
        ] {
            assert_eq!(
                without_verbatim_prefix(Path::new(kept)),
                PathBuf::from(kept)
            );
        }
    }

    #[test]
    fn each_entry_is_taken_once_and_the_queue_is_bounded() {
        // The real queues are process-wide: held from the setup to the last
        // assertion, like every other test that delivers to or drains them.
        let _guard = crate::test_env::lock();
        EXTERNAL_PENDING.lock().unwrap().clear();
        let entry = |n: usize| OpenRequest {
            kind: OpenKind::Local,
            path: format!("/q/{n}"),
            folder: "/q".into(),
            name: n.to_string(),
            is_dir: false,
            ..Default::default()
        };
        {
            let mut pending = PENDING.lock().unwrap();
            pending.clear();
            for n in 0..MAX_PENDING + 3 {
                enqueue(&mut pending, vec![entry(n)]);
            }
        }
        let taken = tauri::async_runtime::block_on(take_open_requests());
        assert_eq!(taken.len(), MAX_PENDING);
        assert_eq!(taken[0], entry(3));
        assert!(tauri::async_runtime::block_on(take_open_requests()).is_empty());
    }

    #[test]
    fn the_bound_trims_what_waited_never_the_delivery_just_made() {
        let entry = |n: usize| OpenRequest {
            kind: OpenKind::Local,
            path: format!("/q/{n}"),
            folder: "/q".into(),
            name: n.to_string(),
            is_dir: false,
            ..Default::default()
        };
        // A full queue, then a selection larger than the bound.
        let mut pending: Vec<_> = (0..MAX_PENDING).map(entry).collect();
        let batch: Vec<_> = (1000..1000 + MAX_PENDING + 44).map(entry).collect();
        enqueue(&mut pending, batch.clone());
        assert_eq!(pending, batch);
        // Room left: the newest waiting entries stay ahead of the delivery.
        let mut pending: Vec<_> = (0..10).map(entry).collect();
        let batch: Vec<_> = (1000..1000 + MAX_PENDING - 4).map(entry).collect();
        enqueue(&mut pending, batch.clone());
        assert_eq!(pending.len(), MAX_PENDING);
        assert_eq!(pending[..4], [entry(6), entry(7), entry(8), entry(9)]);
        assert_eq!(pending[4..], batch[..]);
    }

    #[test]
    fn remote_url_with_credentials_and_port() {
        // The environment is read before the URL password: hold the lock
        // so a variable another test sets never stands in for it.
        let _guard = crate::test_env::lock();
        let req = parse_remote_url("sftp://bob:secret@example.com:2222/var/www/file.txt").unwrap();
        assert_eq!(req.kind, OpenKind::RemoteUrl);
        assert_eq!(req.protocol.as_deref(), Some("sftp"));
        assert_eq!(req.server.as_deref(), Some("example.com"));
        assert_eq!(req.port, Some(2222));
        assert_eq!(req.username.as_deref(), Some("bob"));
        // The URL's password never travels in the request the webview reads:
        // it is bound to an opaque handle in options.launchSecret, held in
        // this process, and provider_connect resolves it there.
        assert_eq!(req.password, None);
        let options = req.options.clone().unwrap();
        assert!(is_handle(&options["launchSecret"]), "{options:?}");
        assert_never_serialized(&req, &["secret"]);
        assert_eq!(req.initial_path.as_deref(), Some("/var/www"));
        assert_eq!(req.folder, "/var/www");
        assert_eq!(req.name, "file.txt");
        assert!(!req.is_dir);
        // Ensure path is redacted
        assert_eq!(req.path, "sftp://bob:***@example.com:2222/var/www/file.txt");
    }

    #[test]
    fn remote_url_trailing_slash_folder() {
        let req = parse_remote_url("sftp://bob:secret@example.com:2222/var/www/").unwrap();
        assert_eq!(req.kind, OpenKind::RemoteUrl);
        assert_eq!(req.initial_path.as_deref(), Some("/var/www/"));
        assert_eq!(req.folder, "/var/www/");
        assert_eq!(req.name, "");
        assert!(req.is_dir);
    }

    #[test]
    fn remote_url_root_path_defaulting() {
        let req = parse_remote_url("ftp://ftp.example.com").unwrap();
        assert_eq!(req.protocol.as_deref(), Some("ftp"));
        assert_eq!(req.server.as_deref(), Some("ftp.example.com"));
        assert_eq!(req.port, Some(21));
        assert_eq!(req.username.as_deref(), Some("anonymous"));
        // No folder named: the app keeps an open tab where it is.
        assert_eq!(req.initial_path, None);
        assert_eq!(req.folder, "/");
        assert_eq!(req.name, "");
        assert!(req.is_dir);
    }

    #[test]
    fn remote_url_schemes_and_default_ports() {
        let cases = [
            ("sftp://example.com/", "sftp", 22),
            ("scp://example.com/", "scp", 22),
            ("ssh://example.com/", "sftp", 22),
            ("ftp://example.com/", "ftp", 21),
            ("ftps://example.com/", "ftps", 990),
            // FTP with explicit TLS on the FTP port (was FTPS on 990).
            ("ftpes://example.com/", "ftp", 21),
            ("webdav://example.com/", "webdav", 80),
            ("webdavs://example.com/", "webdav", 443),
            // The CLI's WebDAV aliases open in the app too (#1534).
            ("http://example.com/", "webdav", 80),
            ("https://example.com/", "webdav", 443),
            ("s3://example.com/?bucket=b", "s3", 443),
            ("immich://example.com/", "immich", 2283),
        ];
        for (raw, expected_proto, expected_port) in cases {
            let req = parse_remote_url(raw).unwrap();
            assert_eq!(req.protocol.as_deref(), Some(expected_proto), "{raw}");
            assert_eq!(req.port, Some(expected_port), "{raw}");
        }
    }

    #[test]
    fn remote_url_percent_encoding_decoding() {
        // The environment is read before the URL password: hold the lock
        // so a variable another test sets never stands in for it.
        let _guard = crate::test_env::lock();
        let req = parse_remote_url(
            "sftp://user%40work.com:p%40ss%23123@host:22/my%20folder/file%201.txt",
        )
        .unwrap();
        assert_eq!(req.username.as_deref(), Some("user@work.com"));
        assert_eq!(req.password, None);
        assert_never_serialized(&req, &["p@ss#123"]);
        assert!(is_handle(&req.options.clone().unwrap()["launchSecret"]));
        assert_eq!(req.folder, "/my folder");
        assert_eq!(req.name, "file 1.txt");
        assert_eq!(req.initial_path.as_deref(), Some("/my folder"));
    }

    /// The variables an SFTP launch reads its secret from.
    const SFTP_SECRET_VARS: &[&str] = &["SFTP_PASSWORD", "AEROFTP_PASSWORD"];

    #[test]
    fn remote_url_env_var_password_fallback() {
        let _guard = crate::test_env::lock();
        let request = |env: &[(&str, &str)], raw: &str| {
            with_env(SFTP_SECRET_VARS, env, || parse_remote_url(raw).unwrap())
        };
        // An environment secret never travels in the request: it is bound
        // to a handle, and the connect resolves it in Rust.
        for (var, value) in [
            ("SFTP_PASSWORD", "env_sftp_secret"),
            ("AEROFTP_PASSWORD", "env_generic_secret"),
        ] {
            let req = request(&[(var, value)], "sftp://alice@host/");
            assert_eq!(req.password, None, "{var}");
            assert_never_serialized(&req, &[value]);
            assert!(
                is_handle(&req.options.clone().unwrap()["launchSecret"]),
                "{var}"
            );
            // The handle resolves in Rust while the variable still holds the
            // secret: the connect reads it again at connect time.
            let connected = with_env(SFTP_SECRET_VARS, &[(var, value)], || {
                webview_params(&req)
                    .to_provider_config()
                    .map(|config| config.password.unwrap_or_default())
            });
            assert_eq!(connected.as_deref(), Ok(value), "{var}");
        }
        let req = request(&[], "sftp://alice@host/");
        assert_eq!(req.password, None);
        assert!(req.options.is_none() || !req.options.unwrap().contains_key("launchSecret"));
    }

    #[test]
    fn launch_destination_refuses_a_connection_with_certificate_checks_off() {
        let options: BTreeMap<String, serde_json::Value> =
            [("verifyCert".to_string(), serde_json::json!(false))]
                .into_iter()
                .collect();
        let err = launch_destination("webdav", "dav.example.com", 443, "bob", None, &options)
            .unwrap_err();
        assert!(err.contains("verified TLS"), "{err}");
        // The same link with checks on binds normally, transport included.
        let options: BTreeMap<String, serde_json::Value> = [
            ("verifyCert".to_string(), serde_json::json!(true)),
            ("webdavScheme".to_string(), serde_json::json!("https")),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            launch_destination("webdav", "dav.example.com", 443, "bob", None, &options).unwrap(),
            "WebDav https://dav.example.com:443"
        );
    }

    #[test]
    fn launch_destination_resolves_a_preset_port_through_the_full_conversion() {
        // port 0 is "unset" through ProviderConnectionParams::to_provider_config,
        // so the provider preset's port wins: hetzner-storage-box dials 23.
        let preset_port = crate::connection_manifest::preset("hetzner-storage-box")
            .and_then(|preset| preset.defaults.get("port"))
            .and_then(|port| port.as_u64())
            .and_then(|port| u16::try_from(port).ok())
            .expect("hetzner-storage-box preset port");
        assert_eq!(
            launch_destination(
                "sftp",
                "example.com",
                0,
                "bob",
                Some("hetzner-storage-box"),
                &BTreeMap::new(),
            )
            .unwrap(),
            format!("Sftp example.com:{preset_port}")
        );
    }

    #[test]
    fn profile_flag_parsing() {
        let argv1 = ["aeroftp", "--profile", "Production NAS"];
        let reqs1 = from_argv(&argv1, None);
        assert_eq!(reqs1.len(), 1);
        assert_eq!(reqs1[0].kind, OpenKind::Profile);
        assert_eq!(reqs1[0].profile_name.as_deref(), Some("Production NAS"));
        assert_eq!(reqs1[0].name, "Production NAS");
        assert_eq!(reqs1[0].path, "profile://Production NAS");

        let argv2 = ["aeroftp", "--profile=Home Lab"];
        let reqs2 = from_argv(&argv2, None);
        assert_eq!(reqs2.len(), 1);
        assert_eq!(reqs2[0].kind, OpenKind::Profile);
        assert_eq!(reqs2[0].profile_name.as_deref(), Some("Home Lab"));

        // Empty profile name should be ignored
        let argv3 = ["aeroftp", "--profile", "", "--profile="];
        let reqs3 = from_argv(&argv3, None);
        assert!(reqs3.is_empty());
    }

    #[test]
    fn interleaved_profile_and_remote_url() {
        let argv = ["aeroftp", "--profile", "Dev Box", "sftp://bob@host/data/"];
        let reqs = from_argv(&argv, None);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].kind, OpenKind::Profile);
        assert_eq!(reqs[0].profile_name.as_deref(), Some("Dev Box"));
        assert_eq!(reqs[1].kind, OpenKind::RemoteUrl);
        assert_eq!(reqs[1].server.as_deref(), Some("host"));
    }

    #[test]
    fn the_app_opens_every_scheme_the_launch_table_has() {
        // The environment is read before the URL password: hold the lock
        // so a variable another test sets never stands in for it.
        let _guard = crate::test_env::lock();
        use crate::launch_url::{example_url, LaunchAuth, LAUNCH_SCHEMES};
        for entry in LAUNCH_SCHEMES {
            let url = example_url(entry);
            assert!(is_remote_url(&url), "{url}");
            let request = parse_remote_url(&url).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(request.kind, OpenKind::RemoteUrl, "{url}");
            assert_eq!(request.protocol.as_deref(), Some(entry.token), "{url}");
            assert_eq!(request.sign_in, entry.auth == LaunchAuth::Account, "{url}");
            if request.sign_in {
                assert_eq!(request.password, None, "{url}");
            } else {
                assert!(
                    request.server.as_deref().is_some_and(|s| !s.is_empty()),
                    "{url}"
                );
            }
        }
        assert!(parse_remote_url("gopher://host/").is_none());
    }

    /// What the webview reads for `dosya:///Documents/?workspace=ws_team`. The
    /// page test that saves such a link as a profile reads this line
    /// (`src/utils/launchUrlProfile.test.ts`).
    const DOSYA_LINK_REQUEST: &str = r#"{"kind":"remoteUrl","path":"dosya:///Documents/?workspace=ws_team","folder":"/Documents/","name":"","isDir":true,"protocol":"dosya","server":"api.dosya.dev","port":443,"initialPath":"/Documents/","options":{"bucket":"ws_team"},"origin":"commandLine"}"#;

    #[test]
    fn launch_urls_carry_the_account_fields_in_the_apps_option_spelling() {
        let s3 = parse_remote_url(
            "s3://AKID@minio.lan:9000/photos/?bucket=b1&region=eu-west-1&path_style=true",
        )
        .unwrap();
        assert_eq!(s3.server.as_deref(), Some("minio.lan"));
        assert_eq!(s3.port, Some(9000));
        assert_eq!(s3.username.as_deref(), Some("AKID"));
        let options = s3.options.unwrap();
        assert_eq!(options["bucket"], "b1");
        assert_eq!(options["region"], "eu-west-1");
        assert_eq!(options["pathStyle"], true);
        assert_eq!(s3.initial_path.as_deref(), Some("/photos/"));

        let b2 = parse_remote_url("b2://KEYID@my-bucket/x/").unwrap();
        assert_eq!(b2.protocol.as_deref(), Some("backblaze"));
        assert_eq!(b2.server.as_deref(), Some("api.backblazeb2.com"));
        assert_eq!(b2.username.as_deref(), Some("KEYID"));
        assert_eq!(b2.options.unwrap()["bucket"], "my-bucket");

        let kdrive = parse_remote_url("kdrive://123456/").unwrap();
        assert_eq!(kdrive.options.unwrap()["bucket"], "123456");

        // The workspace a link names reaches the connection, for a key that
        // opens several.
        let mut dosya = parse_remote_url("dosya:///Documents/?workspace=ws_team").unwrap();
        // A key in the environment of the test run would add its handle.
        if let Some(options) = dosya.options.as_mut() {
            options.remove("launchSecret");
        }
        assert_eq!(
            serde_json::to_value(&dosya).unwrap(),
            serde_json::from_str::<serde_json::Value>(DOSYA_LINK_REQUEST).unwrap()
        );

        let azure =
            parse_remote_url("azure://acct@acct.blob.core.windows.net/?container=c1").unwrap();
        assert_eq!(azure.options.unwrap()["bucket"], "c1");

        let immich = parse_remote_url("immich://10.0.0.2:2283/?scheme=http").unwrap();
        assert_eq!(immich.server.as_deref(), Some("http://10.0.0.2:2283"));

        let github = parse_remote_url("github://owner/repo@dev").unwrap();
        assert_eq!(github.server.as_deref(), Some("owner/repo"));
        assert_eq!(github.options.unwrap()["githubBranch"], "dev");

        // The GitLab backend reads the project from the host: the URL's path
        // is the project, never a folder inside it.
        let gitlab = parse_remote_url("gitlab://gitlab.com/group/project@dev").unwrap();
        assert_eq!(gitlab.server.as_deref(), Some("gitlab.com/group/project"));
        assert_eq!(gitlab.initial_path, None);
        assert_eq!(gitlab.options.unwrap()["githubBranch"], "dev");

        let ftpes = parse_remote_url("ftpes://u@h/").unwrap();
        assert_eq!(ftpes.protocol.as_deref(), Some("ftp"));
        assert_eq!(ftpes.port, Some(21));
        assert_eq!(ftpes.options.unwrap()["tlsMode"], "explicit");
    }

    /// Every variable the S3 chain reads: a test clears the ones the
    /// developer's shell holds, so an inherited key never decides it.
    const AWS_CHAIN_VARS: &[&str] = &[
        "AEROFTP_PASSWORD",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_CONFIG_FILE",
    ];

    /// Run `run` with the AWS tools' files in a temporary folder and only the
    /// variables of `env` set among the chain's, restoring the inherited ones
    /// after. The caller holds the env lock.
    fn with_aws_files<T>(
        credentials: &str,
        config: &str,
        env: &[(&str, &str)],
        run: impl FnOnce() -> T,
    ) -> T {
        let dir = tempfile::tempdir().unwrap();
        let credentials_path = dir.path().join("credentials");
        let config_path = dir.path().join("config");
        std::fs::write(&credentials_path, credentials).unwrap();
        std::fs::write(&config_path, config).unwrap();
        let credentials_path = credentials_path.to_str().unwrap();
        let config_path = config_path.to_str().unwrap();
        let mut set = vec![
            ("AWS_SHARED_CREDENTIALS_FILE", credentials_path),
            ("AWS_CONFIG_FILE", config_path),
        ];
        set.extend_from_slice(env);
        with_env(AWS_CHAIN_VARS, &set, run)
    }

    /// Run `run` with `names` cleared and only `env` set among them,
    /// restoring the inherited values after. The caller holds the env lock.
    fn with_env<T>(names: &[&str], env: &[(&str, &str)], run: impl FnOnce() -> T) -> T {
        let inherited: Vec<(&str, Option<std::ffi::OsString>)> = names
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        // SAFETY: set_var and remove_var need that no other thread reads or writes the environment during the call. Callers hold test_env::lock() per this helper's contract, which serializes the tests that take it. Other parallel tests (any reader, or a writer that does not take the lock) are not excluded: an accepted test-only risk, never reached in a release build.
        unsafe {
            for name in names {
                std::env::remove_var(name);
            }
            for (name, value) in env {
                std::env::set_var(name, value);
            }
        }
        let result = run();
        // SAFETY: as above: the caller's test_env::lock() still serializes the tests that take it; inherited is the snapshot taken before the run. Other parallel tests (any reader, or a writer that does not take the lock) are not excluded: an accepted test-only risk, never reached in a release build.
        unsafe {
            for (name, value) in inherited {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        result
    }

    /// CodeRabbit 5051091381 on #1789: a session token of the AWS tools goes in
    /// clear with every request over HTTP, and the app could not say so: the
    /// link tells it that there is one, never which.
    #[test]
    fn an_s3_link_says_whether_the_aws_tools_give_a_session_token() {
        let _guard = crate::test_env::lock();
        const KEYS: &str =
            "[default]\naws_access_key_id = FILEKEY\naws_secret_access_key = filesecret\n";
        let with_token = format!("{KEYS}aws_session_token = filetoken\n");
        let url = "s3://minio.lan:9000/?bucket=b1";
        let from_env = [
            ("AWS_ACCESS_KEY_ID", "ENVKEY"),
            ("AWS_SECRET_ACCESS_KEY", "envsecret"),
            ("AWS_SESSION_TOKEN", "envtoken"),
        ];
        for (case, files, env, expected) in [
            ("files with a token", with_token.as_str(), &[][..], true),
            ("files without one", KEYS, &[][..], false),
            ("variables with a token", KEYS, &from_env[..], true),
            // The token belongs to another secret, and is not sent.
            (
                "a secret of AeroFTP's own",
                with_token.as_str(),
                &[("AEROFTP_PASSWORD", "own")][..],
                false,
            ),
        ] {
            let request = with_aws_files(files, "", env, || parse_remote_url(url).unwrap());
            assert!(
                is_handle(&request.options.clone().unwrap()["launchSecret"]),
                "setup: {case}"
            );
            let sent = serde_json::to_value(&request).unwrap();
            assert_eq!(
                sent.get("hasSessionToken").is_some_and(|v| v == true),
                expected,
                "{case}"
            );
            assert_never_serialized(&request, &["filetoken", "envtoken"]);
        }
    }

    /// CodeRabbit 5052569103 on #1789: a secret typed in the dialog replaces
    /// the AWS tools' own, whose session token is then not sent.
    #[test]
    fn a_secret_typed_in_the_dialog_leaves_no_session_token() {
        let _guard = crate::test_env::lock();
        let files = "[default]\naws_access_key_id = FILEKEY\naws_secret_access_key = filesecret\naws_session_token = filetoken\n";
        for (typed, secret, token) in [
            (None, "filesecret", Some("filetoken")),
            (Some("typedsecret"), "typedsecret", None),
        ] {
            let (request, connect) = with_aws_files(files, "", &[], || {
                let request = launch_url_request("s3://minio.lan:9000/?bucket=b1", typed).unwrap();
                let connect = webview_params(&request).to_provider_config().unwrap();
                (request, connect)
            });
            assert_eq!(
                connect.password.as_deref(),
                Some(secret),
                "setup: {typed:?}"
            );
            assert_eq!(
                connect.extra.get("session_token").map(String::as_str),
                token,
                "the token sent: {typed:?}"
            );
            assert_eq!(
                request.has_session_token,
                token.is_some(),
                "the token told to the app: {typed:?}"
            );
        }
    }

    #[test]
    fn an_s3_url_without_keys_reads_the_aws_chain() {
        let _guard = crate::test_env::lock();
        let request = with_aws_files(
            "[default]\naws_access_key_id = FILEKEY\naws_secret_access_key = filesecret\naws_session_token = filetoken\n",
            "[default]\nregion = eu-west-3\n",
            &[],
            || parse_remote_url("s3://minio.lan:9000/?bucket=b1").unwrap(),
        );
        assert_eq!(request.username.as_deref(), Some("FILEKEY"));
        // The chain's secret and token stay in Rust: the request the webview
        // reads carries only the handle provider_connect resolves.
        assert_eq!(request.password, None);
        assert_never_serialized(&request, &["filesecret", "filetoken"]);
        let options = request.options.clone().unwrap();
        assert!(is_handle(&options["launchSecret"]), "{options:?}");
        assert!(!options.contains_key("sessionToken"));
        assert_eq!(options["region"], "eu-west-3");
        assert_eq!(request.provider_id.as_deref(), Some("minio"));

        // The AWS variables win over the files.
        let request = with_aws_files(
            "[default]\naws_access_key_id = FILEKEY\naws_secret_access_key = filesecret\n",
            "",
            &[
                ("AWS_ACCESS_KEY_ID", "ENVKEY"),
                ("AWS_SECRET_ACCESS_KEY", "envsecret"),
            ],
            || parse_remote_url("s3://minio.lan:9000/?bucket=b1").unwrap(),
        );
        assert_eq!(request.username.as_deref(), Some("ENVKEY"));
        assert_eq!(request.password, None);
        assert_never_serialized(&request, &["envsecret", "filesecret"]);
        assert!(is_handle(&request.options.unwrap()["launchSecret"]));

        // A key id from the URL beside a bare AWS secret: the handle keeps
        // that provenance, so the connect pairs the two again.
        let (request, connect) = with_aws_files(
            "[default]\naws_access_key_id = FILEKEY\naws_secret_access_key = filesecret\n",
            "",
            &[("AWS_SECRET_ACCESS_KEY", "envsecret")],
            || {
                let request = parse_remote_url("s3://URLKEY@minio.lan:9000/?bucket=b1").unwrap();
                let connect = webview_params(&request)
                    .to_provider_config()
                    .map(|config| config.password.unwrap_or_default());
                (request, connect)
            },
        );
        assert_eq!(request.username.as_deref(), Some("URLKEY"));
        assert_eq!(request.password, None);
        assert_never_serialized(&request, &["envsecret", "filesecret"]);
        assert_eq!(connect.as_deref(), Ok("envsecret"));
    }

    /// The connect parameters the webview builds from a launch request
    /// (`openRemoteUrlSession` then `buildProviderParams` in App.tsx), for
    /// the fields a connection reads: an absent port is the protocol's, and
    /// an S3 endpoint is the stored one, else a non-AWS host
    /// (`resolveProfileS3Location`).
    fn webview_params(request: &OpenRequest) -> crate::provider_commands::ProviderConnectionParams {
        let options = request.options.clone().unwrap_or_default();
        let text = |key: &str| {
            options
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        let protocol = request.protocol.clone().unwrap();
        let server = request.server.clone().unwrap_or_default();
        let endpoint = text("endpoint").or_else(|| {
            (protocol == "s3"
                && crate::bridge_shared::map_s3_provider_from_endpoint(&server) != "amazon-s3")
                .then(|| server.clone())
        });
        let port = request.port.unwrap_or_else(|| {
            crate::connection_manifest::connection_spec(&protocol)
                .map_or(0, |spec| spec.default_port)
        });
        serde_json::from_value(serde_json::json!({
            "protocol": protocol,
            "provider_id": request.provider_id,
            "server": server,
            "port": port,
            "username": request.username.clone().unwrap_or_default(),
            "password": request.password.clone().unwrap_or_default(),
            "launch_secret": text("launchSecret"),
            "bucket": text("bucket"),
            "region": text("region").unwrap_or_else(|| "us-east-1".to_string()),
            "endpoint": endpoint,
            "path_style": options.get("pathStyle").and_then(serde_json::Value::as_bool),
            "tls_mode": text("webdavScheme"),
            "verify_cert": true,
            "allow_cleartext_endpoint": false,
            "allow_cleartext_storage": false,
        }))
        .unwrap()
    }

    #[test]
    fn an_s3_endpoint_without_a_port_beside_a_host_port_still_reads_its_secret() {
        // The endpoint names no port and the host names 9000: the request
        // drops the host's port, the webview fills 443, and the binding
        // must see that same address.
        let _guard = crate::test_env::lock();
        let sentinel = "sentinel-endpoint-port-8d02";
        let vars = [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AEROFTP_PASSWORD",
        ];
        for env in [
            &[("AWS_SECRET_ACCESS_KEY", sentinel)][..],
            &[("AEROFTP_PASSWORD", sentinel)][..],
        ] {
            let connected = with_env(&vars, &[], || {
                with_aws_files("", "", env, || {
                    let request = parse_remote_url(
                        "s3://KEY@minio.lan:9000/?bucket=b1&endpoint=https://storage.example.com",
                    )
                    .unwrap();
                    assert_eq!(request.port, None);
                    assert_never_serialized(&request, &[sentinel]);
                    webview_params(&request)
                        .to_provider_config()
                        .map(|config| config.password)
                })
            });
            assert_eq!(connected, Ok(Some(sentinel.to_string())), "{env:?}");
        }
    }

    #[test]
    fn a_launch_secret_reaches_only_the_address_the_link_named() {
        // The webview keeps the link's server and handle but moves what the
        // connection reaches: an S3 endpoint, an AWS region spliced into the
        // host, the bucket a virtual-hosted request puts in the host, the
        // Azure account, a Swift auth host, or the TLS check. Each refuses
        // and never yields the secret; the link's own connection reads it.
        let _guard = crate::test_env::lock();
        let sentinel = "sentinel-launch-destination-41c7";
        type Edit = fn(&mut crate::provider_commands::ProviderConnectionParams);
        type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [(&'a str, Edit)]);
        let cases: &[Case] = &[
            (
                "s3://minio.lan:9443/?bucket=b1",
                &[
                    ("AWS_ACCESS_KEY_ID", "ENVKEY"),
                    ("AWS_SECRET_ACCESS_KEY", sentinel),
                ],
                &[
                    ("endpoint to another host", |p| {
                        p.endpoint = Some("https://evil.example".into())
                    }),
                    ("endpoint to another port", |p| {
                        p.endpoint = Some("https://minio.lan:9000".into())
                    }),
                    ("endpoint in cleartext", |p| {
                        p.endpoint = Some("http://minio.lan:9443".into())
                    }),
                    ("another bucket", |p| {
                        p.bucket = Some("evil.example#".into())
                    }),
                    ("certificate check off", |p| p.verify_cert = Some(false)),
                    ("cleartext allowed", |p| {
                        p.allow_cleartext_endpoint = Some(true)
                    }),
                ],
            ),
            (
                "s3://s3.amazonaws.com/?bucket=b1&region=eu-west-1",
                &[
                    ("AWS_ACCESS_KEY_ID", "ENVKEY"),
                    ("AWS_SECRET_ACCESS_KEY", sentinel),
                ],
                &[
                    ("a region that is a host", |p| {
                        p.region = Some("evil.example/".into())
                    }),
                    ("an endpoint off AWS", |p| {
                        p.endpoint = Some("s3.amazonaws.com.evil.example".into())
                    }),
                ],
            ),
            (
                "azure://account@account.blob.core.windows.net/?container=c1",
                &[("AZURE_STORAGE_KEY", sentinel)],
                &[("another server", |p| p.server = "evil.example".into())],
            ),
            (
                // The shared service host: the account names the endpoint.
                "azure://account@blob.core.windows.net/?container=c1",
                &[("AZURE_STORAGE_KEY", sentinel)],
                &[("another account", |p| p.username = "evil".into())],
            ),
            (
                "swift://user@keystone.example.com:5000/",
                &[("ST_KEY", sentinel)],
                &[
                    ("another auth host", |p| {
                        p.server = "evil.example:5000".into()
                    }),
                    ("cleartext storage", |p| {
                        p.allow_cleartext_storage = Some(true)
                    }),
                    ("cleartext sign-in", |p| p.allow_cleartext_auth = Some(true)),
                ],
            ),
        ];
        let vars = [
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AZURE_STORAGE_KEY",
            "ST_KEY",
            "OS_PASSWORD",
            "AEROFTP_PASSWORD",
        ];
        for (url, env, edits) in cases {
            with_env(&vars, &[], || {
                with_aws_files("", "", env, || {
                    let request = parse_remote_url(url).unwrap();
                    assert_never_serialized(&request, &[sentinel]);
                    let connected = webview_params(&request).to_provider_config();
                    assert_eq!(
                        connected.map(|config| config.password),
                        Ok(Some(sentinel.to_string())),
                        "{url}: the link's own connection"
                    );
                    for (what, edit) in *edits {
                        let mut params = webview_params(&request);
                        edit(&mut params);
                        let outcome = params.to_provider_config();
                        let err = outcome
                            .err()
                            .unwrap_or_else(|| panic!("{url}: {what} was accepted"));
                        assert!(!err.contains(sentinel), "{url}: {what}: {err}");
                    }
                })
            });
        }
    }

    fn is_handle(value: &serde_json::Value) -> bool {
        value.as_str().is_some_and(|handle| {
            handle.len() == 32 && handle.chars().all(|c| c.is_ascii_hexdigit())
        })
    }

    /// The JSON the webview receives through `take_open_requests` holds none
    /// of `secrets`.
    fn assert_never_serialized(request: &OpenRequest, secrets: &[&str]) {
        let json = serde_json::to_string(request).unwrap();
        for secret in secrets {
            assert!(
                !json.contains(secret),
                "{secret} reaches the webview: {json}"
            );
        }
    }

    #[test]
    fn an_s3_url_password_stays_in_rust_and_aeroftp_password_stays_in_rust() {
        let _guard = crate::test_env::lock();
        let request = with_aws_files("", "", &[], || {
            parse_remote_url("s3://KEY:urlsecret@minio.lan:9000/?bucket=b1").unwrap()
        });
        // The URL's own secret access key is bound to a handle like any
        // launch secret: no cleartext reaches the webview.
        assert_eq!(request.password, None);
        assert_never_serialized(&request, &["urlsecret"]);
        assert!(is_handle(&request.options.unwrap()["launchSecret"]));
        let request = with_aws_files("", "", &[("AEROFTP_PASSWORD", "aeroftpsecret")], || {
            parse_remote_url("s3://KEY@minio.lan:9000/?bucket=b1").unwrap()
        });
        assert_eq!(request.password, None);
        assert_never_serialized(&request, &["aeroftpsecret"]);
        assert!(is_handle(&request.options.unwrap()["launchSecret"]));
    }

    #[test]
    fn no_environment_secret_of_a_provider_scheme_reaches_the_webview() {
        // Every scheme with a secret variable, read from the table: a new
        // one is covered when it is added.
        let _guard = crate::test_env::lock();
        let sentinel = "sentinel-provider-secret-5a9e";
        for scheme in crate::launch_url::LAUNCH_SCHEMES
            .iter()
            .filter(|scheme| scheme.auth == crate::launch_url::LaunchAuth::Server)
        {
            for var in scheme
                .secret_env
                .iter()
                .copied()
                .chain(["AEROFTP_PASSWORD"])
            {
                let url = crate::launch_url::example_url(scheme);
                // The outer call puts the variable back as it was.
                let outcome = with_env(&[var], &[], || {
                    with_aws_files("", "", &[(var, sentinel)], || {
                        let request = parse_remote_url(&url)?;
                        // The connect the webview makes from the request.
                        let connected = webview_params(&request)
                            .to_provider_config()
                            .map(|config| config.password.unwrap_or_default());
                        Some((request, connected))
                    })
                });
                let Some((request, connected)) = outcome else {
                    continue;
                };
                // Every scheme's environment secret is bound to a handle:
                // none reaches the webview in the request.
                assert_never_serialized(&request, &[sentinel]);
                assert_eq!(request.password, None);
                let options = request.options.clone().unwrap_or_default();
                assert!(
                    options.get("launchSecret").is_some_and(is_handle),
                    "{} with {var}: {options:?}",
                    scheme.scheme
                );
                assert_eq!(
                    connected.as_deref(),
                    Ok(sentinel),
                    "{} with {var}: the link's own connect reads the secret",
                    scheme.scheme
                );
            }
        }
    }

    #[test]
    fn an_inherited_aws_identity_never_decides_a_test() {
        // The developer's shell holds another identity and profile: the
        // helper clears them for the run and puts them back after.
        let _guard = crate::test_env::lock();
        let inherited: Vec<_> = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_PROFILE"]
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        // SAFETY: set_var and remove_var need that no other thread reads or writes the environment during the call. The _guard taken at the top of this test holds test_env::lock(), which serializes the tests that take it. Other parallel tests (any reader, or a writer that does not take the lock) are not excluded: an accepted test-only risk, never reached in a release build.
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", "SHELLKEY");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "shellsecret");
            std::env::set_var("AWS_PROFILE", "other");
        }
        let request = with_aws_files(
            "[default]\naws_access_key_id = FILEKEY\naws_secret_access_key = filesecret\n",
            "",
            &[],
            || parse_remote_url("s3://minio.lan:9000/?bucket=b1").unwrap(),
        );
        assert_eq!(request.username.as_deref(), Some("FILEKEY"));
        assert_eq!(request.password, None);
        assert_never_serialized(&request, &["filesecret", "shellsecret"]);
        assert_eq!(
            std::env::var("AWS_ACCESS_KEY_ID").as_deref(),
            Ok("SHELLKEY")
        );
        // SAFETY: as above: _guard still holds test_env::lock(); inherited is the snapshot taken at the top of this test. Other parallel tests (any reader, or a writer that does not take the lock) are not excluded: an accepted test-only risk, never reached in a release build.
        unsafe {
            for (name, value) in inherited {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    #[test]
    fn an_s3_endpoint_names_its_preset_and_the_region_it_carries() {
        let _guard = crate::test_env::lock();
        let request = with_aws_files("", "", &[], || {
            parse_remote_url(
                "s3://KEY:secret@s3.eu-central-2.wasabisys.com/?bucket=b1&region=us-east-1",
            )
            .unwrap()
        });
        assert_eq!(request.provider_id.as_deref(), Some("wasabi"));
        assert_eq!(request.options.unwrap()["region"], "eu-central-2");

        let generic = with_aws_files("", "", &[], || {
            parse_remote_url("s3://KEY:secret@storage.example.net/?bucket=b1").unwrap()
        });
        assert_eq!(generic.provider_id.as_deref(), Some("custom-s3"));
        assert!(!generic.options.unwrap().contains_key("region"));
    }

    #[test]
    fn a_link_that_names_no_folder_carries_none_and_a_slash_names_the_root() {
        for (bare, root) in [
            ("sftp://u@h.example", "sftp://u@h.example/"),
            ("ftp://h.example", "ftp://h.example/"),
            ("dropbox://work", "dropbox://work/"),
        ] {
            let none = parse_remote_url(bare).unwrap();
            assert_eq!(none.initial_path, None, "{bare}");
            let slash = parse_remote_url(root).unwrap();
            assert_eq!(slash.initial_path.as_deref(), Some("/"), "{root}");
            assert_eq!(none.sign_in, slash.sign_in, "{bare}");
        }
        let empty_host = parse_remote_url("dropbox:///").unwrap();
        assert_eq!(empty_host.initial_path.as_deref(), Some("/"));
    }

    #[test]
    fn a_sign_in_url_names_the_account_and_never_a_secret() {
        let request = parse_remote_url("dropbox://work:hunter2@/Photos/")
            .or_else(|| parse_remote_url("dropbox://work/Photos/"));
        let request = request.unwrap();
        assert!(request.sign_in);
        assert_eq!(request.password, None);
        assert_eq!(request.username, None);
        assert_eq!(request.initial_path.as_deref(), Some("/Photos/"));
        assert!(!request.path.contains("hunter2"));
        let named = parse_remote_url("onedrive://work/Reports").unwrap();
        assert_eq!(named.server.as_deref(), Some("work"));
        // Without the final `/` the last name is a file to select in its
        // folder, which is why the notices write `<profile name>/folder/`.
        assert_eq!(named.initial_path.as_deref(), Some("/"));
        assert_eq!((named.name.as_str(), named.is_dir), ("Reports", false));
        let folder = parse_remote_url("onedrive://work/Reports/").unwrap();
        assert_eq!(folder.initial_path.as_deref(), Some("/Reports/"));
        assert!(folder.is_dir);
    }

    #[test]
    fn the_environment_secret_wins_over_the_url_password_as_in_the_cli() {
        let _guard = crate::test_env::lock();
        // The handle resolves in Rust while the variable still holds the
        // secret: the connect reads it again at connect time.
        let password = |env: &[(&str, &str)]| {
            with_env(SFTP_SECRET_VARS, env, || {
                let req = parse_remote_url("sftp://alice:url_secret@host/").unwrap();
                assert_eq!(req.password, None);
                assert!(is_handle(&req.options.clone().unwrap()["launchSecret"]));
                webview_params(&req)
                    .to_provider_config()
                    .map(|config| config.password)
                    .unwrap_or(None)
            })
        };
        assert_eq!(
            password(&[("SFTP_PASSWORD", "env_sftp_secret")]).as_deref(),
            Some("env_sftp_secret")
        );
        assert_eq!(
            password(&[("AEROFTP_PASSWORD", "env_generic_secret")]).as_deref(),
            Some("env_generic_secret")
        );
        // With neither variable set, whatever the developer's shell holds,
        // the URL's own password is the one read: bound to a handle, so the
        // request carries no cleartext either way.
        with_env(SFTP_SECRET_VARS, &[], || {
            let req = parse_remote_url("sftp://alice:url_secret@host/").unwrap();
            assert_eq!(req.password, None);
            assert!(is_handle(&req.options.clone().unwrap()["launchSecret"]));
            assert_never_serialized(&req, &["url_secret"]);
            let resolved = webview_params(&req)
                .to_provider_config()
                .map(|config| config.password.unwrap_or_default());
            assert_eq!(resolved.as_deref(), Ok("url_secret"));
        });
    }

    #[test]
    fn a_webdav_url_keeps_the_transport_it_names() {
        let options = |raw: &str| parse_remote_url(raw).unwrap().options.unwrap_or_default();
        assert_eq!(options("https://localhost:8080/")["webdavScheme"], "https");
        assert_eq!(
            options("webdavs://dav.example.com:8443/")["webdavScheme"],
            "https"
        );
        assert_eq!(options("http://nas.lan/")["webdavScheme"], "http");
        assert!(!options("webdav://dav.example.com/").contains_key("webdavScheme"));
    }

    #[test]
    fn redact_url_for_log_masks_passwords() {
        assert_eq!(
            crate::launch_url::redact(
                "sftp://admin:VerySecret123@files.corp.internal:2222/var/log"
            ),
            "sftp://admin:***@files.corp.internal:2222/var/log"
        );
        assert_eq!(
            crate::launch_url::redact("ftp://guest@example.com/pub"),
            "ftp://guest@example.com/pub"
        );
        assert_eq!(crate::launch_url::redact("not-a-url"), "not-a-url");
    }

    #[test]
    fn malformed_and_unsupported_urls_return_none() {
        assert_eq!(parse_remote_url("sftp://"), None);
        assert_eq!(parse_remote_url("sftp:///path"), None);
        assert_eq!(parse_remote_url("gopher://host/path"), None);
        assert_eq!(classify("gopher://host/path", None), None);
    }

    #[test]
    fn launch_url_request_delegates_to_the_launch_url_parser() {
        // Isolate the environment: an inherited SFTP_PASSWORD/AEROFTP_PASSWORD
        // must not decide which secret the inline URL password competes with.
        let _guard = crate::test_env::lock();
        with_env(SFTP_SECRET_VARS, &[], || {
            // A valid URL parses into the same RemoteUrl request a second
            // instance would carry.
            let req =
                launch_url_request("sftp://bob:secret@example.com:2222/var/www", None).unwrap();
            assert_eq!(req.kind, OpenKind::RemoteUrl);
            assert_eq!(req.server.as_deref(), Some("example.com"));
            assert_eq!(req.port, Some(2222));
            assert_eq!(req.username.as_deref(), Some("bob"));
            // The request's path is the redacted URL: the password never travels
            // in it, and the error below never repeats it either. The inline
            // password itself travels only as an opaque handle.
            assert!(!req.path.contains("secret"));
            assert_eq!(req.password, None);
            assert!(is_handle(&req.options.clone().unwrap()["launchSecret"]));
            assert_never_serialized(&req, &["secret"]);

            // An unknown scheme returns the parser's error, which lists the
            // supported schemes.
            let err = launch_url_request("gopher://host/path", None).unwrap_err();
            assert!(err.contains("Unsupported URL scheme"), "{err}");
            assert!(err.contains("sftp"), "{err}");

            // A secret-looking query option is refused without echoing its value.
            let err = launch_url_request("s3://bucket?token=abcdef123456", None).unwrap_err();
            assert!(err.contains("never carries a secret"), "{err}");
            assert!(!err.contains("abcdef123456"), "{err}");

            // A raw '/' in the password is rejected without echoing it: the URL
            // parser reads the rest of the password as a port and refuses it.
            let err = launch_url_request("ftp://user:pa/ss@host/", None).unwrap_err();
            assert!(err.contains("Invalid URL"), "{err}");
            assert!(!err.contains("pa/ss"), "{err}");
        });
    }

    #[test]
    fn launch_url_request_masked_password_fills_and_never_leaks() {
        // The environment wins over the URL password, so pin the inline case
        // with the secret variables cleared under the env lock.
        let _guard = crate::test_env::lock();
        with_env(SFTP_SECRET_VARS, &[], || {
            // The masked Password field binds to a handle when the URL carries
            // no inline password: the request the webview reads holds no
            // cleartext secret.
            let req =
                launch_url_request("sftp://bob@example.com/reports", Some("hunter2")).unwrap();
            assert_eq!(req.password, None);
            assert!(is_handle(&req.options.clone().unwrap()["launchSecret"]));
            assert!(!req.path.contains("hunter2"));
            assert_never_serialized(&req, &["hunter2"]);

            // Both an inline URL password and the masked field are refused, and
            // the error repeats neither secret.
            let err = launch_url_request("sftp://bob:inlinepw@example.com/", Some("maskedpw"))
                .unwrap_err();
            assert!(err.contains("not both"), "{err}");
            assert!(!err.contains("inlinepw"), "{err}");
            assert!(!err.contains("maskedpw"), "{err}");

            // An empty masked password changes nothing: the inline URL
            // password still travels only as a handle.
            let req = launch_url_request("sftp://bob:inlinepw@example.com/", Some("")).unwrap();
            assert_eq!(req.password, None);
            assert!(is_handle(&req.options.clone().unwrap()["launchSecret"]));
            assert_never_serialized(&req, &["inlinepw"]);
        });
    }

    #[test]
    fn launch_url_request_drops_the_masked_password_on_a_sign_in_url() {
        // A sign-in (OAuth/account) link never carries the dialog's masked
        // password: it opens through a saved, authorized profile.
        let req = launch_url_request("googledrive://work", Some("hunter2")).unwrap();
        assert!(req.sign_in);
        assert_eq!(req.password, None);
        assert!(!req.path.contains("hunter2"));

        let req = launch_url_request("drive://work/Photos", Some("hunter2")).unwrap();
        assert!(req.sign_in);
        assert_eq!(req.password, None);

        // A direct scheme still takes the masked password, as a handle.
        let req = launch_url_request("sftp://bob@example.com/", Some("hunter2")).unwrap();
        assert!(!req.sign_in);
        assert_eq!(req.password, None);
        assert!(is_handle(&req.options.clone().unwrap()["launchSecret"]));
        assert_never_serialized(&req, &["hunter2"]);
    }

    /// Pin an empty data root for the run, so `url_handlers::enabled` reads
    /// no settings file (every catalog scheme defaults to enabled) instead of
    /// the developer's real one. Callers hold `test_env::lock()`.
    struct DataRootGuard(Option<PathBuf>);
    impl Drop for DataRootGuard {
        fn drop(&mut self) {
            let _ = crate::portable::set_test_data_root(self.0.take());
        }
    }
    fn isolated_data_root() -> (tempfile::TempDir, DataRootGuard) {
        let dir = tempfile::tempdir().unwrap();
        let prev = crate::portable::set_test_data_root(Some(dir.path().to_path_buf()));
        (dir, DataRootGuard(prev))
    }

    #[test]
    fn the_origin_serializes_camel_case_on_every_surface() {
        let _guard = crate::test_env::lock();
        let (_dir, _root) = isolated_data_root();
        let json = serde_json::to_string(&OpenRequest::default()).unwrap();
        assert!(json.contains("\"origin\":\"commandLine\""), "{json}");
        with_env(SFTP_SECRET_VARS, &[], || {
            let req = launch_url_request("sftp://bob@example.com/", None).unwrap();
            let json = serde_json::to_string(&req).unwrap();
            assert!(json.contains("\"origin\":\"connectDialog\""), "{json}");
        });
        let req = external_url("sftp://bob@example.com/").unwrap();
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"origin\":\"urlHandler\""), "{json}");
    }

    #[test]
    fn dav_and_davs_keep_their_transport_and_port() {
        let _guard = crate::test_env::lock();
        let (_dir, _root) = isolated_data_root();
        let dav = parse_remote_url("dav://dav.example.com:8080/dav/files/u/").unwrap();
        assert_eq!(dav.protocol.as_deref(), Some("webdav"));
        assert_eq!(dav.port, Some(8080));
        assert_eq!(dav.options.as_ref().unwrap()["webdavScheme"], "http");
        assert_eq!(dav.origin, LaunchOrigin::CommandLine);
        let davs = parse_remote_url("davs://dav.example.com/").unwrap();
        assert_eq!(davs.port, Some(443));
        assert_eq!(davs.options.as_ref().unwrap()["webdavScheme"], "https");
        // A nonstandard port on the HTTPS alias is kept.
        let davs = parse_remote_url("davs://dav.example.com:8443/").unwrap();
        assert_eq!(davs.port, Some(8443));
        assert_eq!(davs.options.as_ref().unwrap()["webdavScheme"], "https");
        // The external route takes them too, gated on the scheme as written.
        let req = external_url("davs://dav.example.com:8443/x/").unwrap();
        assert_eq!(req.origin, LaunchOrigin::UrlHandler);
        assert_eq!(req.protocol.as_deref(), Some("webdav"));
        assert_eq!(req.port, Some(8443));
        assert_eq!(req.options.as_ref().unwrap()["webdavScheme"], "https");
    }

    #[test]
    fn an_external_url_is_gated_by_the_catalog_and_carries_no_secret() {
        let _guard = crate::test_env::lock();
        let (_dir, _root) = isolated_data_root();
        with_env(
            SFTP_SECRET_VARS,
            &[("SFTP_PASSWORD", "env_sftp_secret")],
            || {
                let req =
                    external_url("sftp://bob:hunter2@example.com:2222/var/www/f.txt").unwrap();
                assert_eq!(req.kind, OpenKind::RemoteUrl);
                assert_eq!(req.origin, LaunchOrigin::UrlHandler);
                assert_eq!(req.protocol.as_deref(), Some("sftp"));
                assert_eq!(req.server.as_deref(), Some("example.com"));
                assert_eq!(req.port, Some(2222));
                // The URL's user name names the account; the inline password and
                // the environment secret are never captured, not even as a handle.
                assert_eq!(req.username.as_deref(), Some("bob"));
                assert_eq!(req.password, None);
                assert!(!req
                    .options
                    .clone()
                    .unwrap_or_default()
                    .contains_key("launchSecret"));
                assert_never_serialized(&req, &["hunter2", "env_sftp_secret"]);
                assert_eq!(req.path, "sftp://bob:***@example.com:2222/var/www/f.txt");
                assert_eq!(req.folder, "/var/www");
                assert_eq!(req.name, "f.txt");
            },
        );
        // Scheme case does not matter for the gate.
        assert!(external_url("SFTP://example.com/").is_some());
        // Outside the installer catalog the gate fails closed, whatever the
        // launch table says; an account scheme is not a handler target either.
        assert_eq!(external_url("gopher://host/"), None);
        assert_eq!(external_url("dropbox:///work"), None);
        assert_eq!(external_url("file:///tmp/x"), None);
        assert_eq!(external_url("not-a-url"), None);
    }

    /// What this module logs, for the assertions on the lines [`deliver`]
    /// writes. The process has one logger: the capture installs once and
    /// keeps only this module's records, so a parallel test's lines do not
    /// mix in. If another logger was installed first nothing is captured, and
    /// the test that reads it fails on the line it expects instead of passing
    /// on an empty capture.
    static DELIVERY_LOG: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

    struct DeliveryLog;

    impl log::Log for DeliveryLog {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            if record.target() == module_path!().trim_end_matches("::tests") {
                if let Ok(mut buffer) = DELIVERY_LOG.lock() {
                    use std::fmt::Write;
                    let _ = writeln!(buffer, "{}", record.args());
                }
            }
        }
        fn flush(&self) {}
    }

    fn install_delivery_log_capture() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let _ = log::set_logger(&DeliveryLog);
            log::set_max_level(log::max_level().max(log::LevelFilter::Info));
        });
        DELIVERY_LOG.lock().unwrap().clear();
    }

    /// A link's fragment can carry a token (`#access_token=...`). Through
    /// every builder that keeps the URL (the OS handler route, the command
    /// line, the Connect to URL dialog) it reaches neither the line
    /// [`deliver`] logs nor the JSON the webview drains with
    /// [`take_open_requests`], and the link still opens its destination.
    #[test]
    fn a_launch_url_fragment_reaches_neither_the_delivery_log_nor_the_webview() {
        let _guard = crate::test_env::lock();
        let (_dir, _root) = isolated_data_root();
        let sentinel = "fragment-sentinel-7c41";
        // (link, the URL every copy keeps, server, port, folder): a user
        // name and a token, then an explicit port, no user name, a folder two
        // levels deep and an `@` in the fragment (which once stretched the
        // log's port mask over the `#` and left the fragment as the host).
        let cases = [
            (
                format!("sftp://alice@fragment.example.com/srv/#access_token={sentinel}"),
                "sftp://alice@fragment.example.com/srv/",
                Some(22),
                "/srv/",
            ),
            (
                format!("sftp://fragment.example.com:2222/srv/data/#user@{sentinel}.example"),
                "sftp://fragment.example.com:2222/srv/data/",
                Some(2222),
                "/srv/data/",
            ),
        ];
        for (raw, kept, port, folder) in &cases {
            let requests = with_env(SFTP_SECRET_VARS, &[], || {
                vec![
                    external_url(raw).expect("an ordinary link with a fragment opens"),
                    parse_remote_url(raw).expect("the command line opens it"),
                    launch_url_request(raw, None).expect("the dialog opens it"),
                ]
            });
            PENDING.lock().unwrap().clear();
            EXTERNAL_PENDING.lock().unwrap().clear();
            install_delivery_log_capture();
            let app = tauri::test::mock_app();
            deliver(app.handle(), requests);
            let logged = DELIVERY_LOG.lock().unwrap().clone();
            assert!(!logged.contains(sentinel), "{logged}");
            assert_eq!(
                logged
                    .matches(&format!("OS open request: RemoteUrl ({kept}"))
                    .count(),
                3,
                "every delivery is logged: {logged}"
            );
            let taken = tauri::async_runtime::block_on(take_open_requests());
            assert_eq!(taken.len(), 3);
            let json = serde_json::to_string(&taken).unwrap();
            assert!(!json.contains(sentinel), "{json}");
            assert!(!json.contains("access_token"), "{json}");
            for request in &taken {
                assert_eq!(request.server.as_deref(), Some("fragment.example.com"));
                assert_eq!(request.port, *port);
                assert_eq!(request.initial_path.as_deref(), Some(*folder));
                assert_eq!(request.path, *kept);
                // A second pass keeps what the first kept.
                assert_eq!(crate::launch_url::redact(&request.path), request.path);
            }
        }
    }

    #[test]
    fn an_external_url_of_a_disabled_scheme_is_refused_before_alias_resolution() {
        let _guard = crate::test_env::lock();
        let (_dir, _root) = isolated_data_root();
        let config = crate::portable::cli_app_config_dir().unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("url-handlers.json"), r#"{"sftp": false}"#).unwrap();
        assert_eq!(external_url("sftp://bob@example.com/"), None);
        // Another catalog scheme stays enabled.
        assert!(external_url("ftp://example.com/").is_some());
        // The gate reads the scheme as written: `davs` is refused when `davs`
        // is off, even though the alias resolves to the enabled `webdav`.
        std::fs::write(config.join("url-handlers.json"), r#"{"davs": false}"#).unwrap();
        assert_eq!(external_url("davs://dav.example.com/"), None);
        assert!(external_url("dav://dav.example.com/").is_some());
    }

    #[test]
    fn an_external_s3_url_reads_no_access_key_and_no_secret_from_the_environment() {
        let _guard = crate::test_env::lock();
        let (_dir, _root) = isolated_data_root();
        with_aws_files(
            "[default]\naws_access_key_id = FILEKEY\naws_secret_access_key = filesecret\n",
            "[default]\nregion = eu-west-3\n",
            &[
                ("AWS_ACCESS_KEY_ID", "ENVKEY"),
                ("AWS_SECRET_ACCESS_KEY", "envsecret"),
                ("AEROFTP_PASSWORD", "aeroftpsecret"),
            ],
            || {
                let req = external_url("s3://minio.lan:9000/?bucket=b1").unwrap();
                assert_eq!(req.kind, OpenKind::RemoteUrl);
                assert_eq!(req.protocol.as_deref(), Some("s3"));
                assert_eq!(req.server.as_deref(), Some("minio.lan"));
                assert_eq!(req.port, Some(9000));
                // No ambient identity: the URL names no access key id, so
                // none comes from the variables or the AWS files, and no
                // secret becomes a handle.
                assert_eq!(req.username, None);
                assert_eq!(req.password, None);
                let options = req.options.clone().unwrap();
                assert_eq!(options["bucket"], "b1");
                assert!(!options.contains_key("launchSecret"));
                assert!(!options.contains_key("region"));
                assert_never_serialized(
                    &req,
                    &[
                        "ENVKEY",
                        "FILEKEY",
                        "envsecret",
                        "filesecret",
                        "aeroftpsecret",
                    ],
                );
                // A key id written in the URL itself is the user name; its
                // secret access key is still not captured.
                let req = external_url("s3://URLKEY:urlsecret@minio.lan:9000/?bucket=b1").unwrap();
                assert_eq!(req.username.as_deref(), Some("URLKEY"));
                assert_eq!(req.password, None);
                assert!(!req.options.clone().unwrap().contains_key("launchSecret"));
                assert_never_serialized(&req, &["urlsecret"]);
                assert_eq!(req.path, "s3://URLKEY:***@minio.lan:9000/?bucket=b1");
                // A host that spells its region signs with it, not with the
                // region of the AWS files.
                let req =
                    external_url("s3://KEY@s3.eu-central-2.wasabisys.com/?bucket=b1").unwrap();
                assert_eq!(req.options.clone().unwrap()["region"], "eu-central-2");
                // The region cases, serialized as the webview receives them:
                // the same file feeds the frontend test that resolves the
                // signing region and the saved-profile reuse from them
                // (`src/utils/externalS3LaunchRequests.test.ts`).
                let cases: Vec<serde_json::Value> = [
                    // absent: the AWS regional host names it
                    "s3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1",
                    // concordant explicit region
                    "s3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1&region=eu-west-1",
                    // global host with an explicit region
                    "s3://KEY@s3.amazonaws.com/?bucket=b1&region=eu-central-1",
                    // conflict: the explicit region is kept as written
                    "s3://KEY@s3.eu-west-1.amazonaws.com/?bucket=b1&region=eu-central-1",
                    // absent: a preset template host names it
                    "s3://KEY@s3.eu-central-2.wasabisys.com/?bucket=b1",
                    // conflict on a preset template host: the explicit region
                    // is kept as written
                    "s3://KEY@s3.eu-central-2.wasabisys.com/?bucket=b1&region=us-east-1",
                ]
                .iter()
                .map(|url| {
                    serde_json::json!({
                        "url": url,
                        "request": serde_json::to_value(external_url(url).unwrap()).unwrap(),
                    })
                })
                .collect();
                let actual = serde_json::to_string_pretty(&cases).unwrap() + "\n";
                let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../src/utils/externalS3LaunchRequests.fixture.json");
                if std::env::var_os("AEROFTP_UPDATE_FIXTURES").is_some() {
                    std::fs::write(&fixture, &actual).unwrap();
                }
                assert_eq!(
                    std::fs::read_to_string(&fixture).unwrap(),
                    actual,
                    "external S3 requests changed: rerun with AEROFTP_UPDATE_FIXTURES=1"
                );
                let region = |i: usize| cases[i]["request"]["options"]["region"].clone();
                assert_eq!(region(0), "eu-west-1");
                assert_eq!(region(1), "eu-west-1");
                assert_eq!(region(2), "eu-central-1");
                assert_eq!(region(3), "eu-central-1");
                assert_eq!(region(4), "eu-central-2");
                assert_eq!(region(5), "us-east-1");
                assert_eq!(cases[0]["request"]["providerId"], "amazon-s3");
                assert_eq!(cases[0]["request"]["options"]["bucket"], "b1");
                // A token nested in the endpoint refuses the link outright.
                assert_eq!(
                    external_url("s3://KEY@storage.example/?bucket=b1&endpoint=https%3A%2F%2Fstorage.example%2F%3Ftoken%3Dsentinel"),
                    None
                );
            },
        );
    }

    #[test]
    fn handler_flags_route_through_the_external_path() {
        let _guard = crate::test_env::lock();
        let (_dir, _root) = isolated_data_root();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, b"x").unwrap();
        let file = file.to_string_lossy().to_string();

        // `--url-handler URL` exactly: one external request.
        let argv = ["aeroftp", "--url-handler", "sftp://bob@h.example:2222/x/"];
        let reqs = from_argv(&argv, None);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].origin, LaunchOrigin::UrlHandler);
        assert_eq!(reqs[0].kind, OpenKind::RemoteUrl);
        assert_eq!(reqs[0].server.as_deref(), Some("h.example"));
        assert_eq!(reqs[0].port, Some(2222));

        // Extra argv after the URL fails closed: nothing opens.
        let argv = ["aeroftp", "--url-handler", "sftp://h.example/x", "extra"];
        assert!(from_argv(&argv, None).is_empty());
        let argv = ["aeroftp", "--url-handler"];
        assert!(from_argv(&argv, None).is_empty());
        // A scheme outside the catalog is refused.
        let argv = ["aeroftp", "--url-handler", "gopher://h/x"];
        assert!(from_argv(&argv, None).is_empty());
        // A handler flag anywhere but first fails the whole argv closed:
        // nothing before it opens either.
        for flag in ["--url-handler", "--desktop-open", "--url-handler=x"] {
            let argv = ["aeroftp", file.as_str(), flag, "sftp://h.example/x"];
            assert!(from_argv(&argv, None).is_empty(), "{flag}");
        }

        // `--desktop-open`: local files through the normal classification,
        // a legacy URL through the external route only; a profile flag is
        // never honored in this form.
        let argv = [
            "aeroftp",
            "--desktop-open",
            file.as_str(),
            "davs://dav.example.com:8443/x/",
            "--profile",
            "Prod",
        ];
        let reqs = from_argv(&argv, None);
        assert_eq!(reqs.len(), 2, "{reqs:?}");
        assert_eq!(reqs[0].kind, OpenKind::Local);
        assert_eq!(reqs[0].origin, LaunchOrigin::CommandLine);
        assert_eq!(reqs[0].name, "notes.txt");
        assert_eq!(reqs[1].kind, OpenKind::RemoteUrl);
        assert_eq!(reqs[1].origin, LaunchOrigin::UrlHandler);
        assert_eq!(reqs[1].protocol.as_deref(), Some("webdav"));
        assert_eq!(reqs[1].port, Some(8443));
        assert!(reqs.iter().all(|r| r.kind != OpenKind::Profile));

        // A plain URL on the command line keeps the full launch route.
        with_env(SFTP_SECRET_VARS, &[], || {
            let argv = ["aeroftp", "sftp://bob:secret@h.example/x/"];
            let reqs = from_argv(&argv, None);
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].origin, LaunchOrigin::CommandLine);
            assert!(is_handle(&reqs[0].options.clone().unwrap()["launchSecret"]));
        });
    }

    #[test]
    fn the_external_queue_is_bounded_and_dedups_within_two_seconds() {
        let entry = |n: usize| OpenRequest {
            kind: OpenKind::RemoteUrl,
            path: format!("sftp://h.example/{n}"),
            origin: LaunchOrigin::UrlHandler,
            ..Default::default()
        };
        let t0 = std::time::Instant::now();
        let mut pending: Vec<(OpenRequest, std::time::Instant)> = Vec::new();
        // The same link delivered twice within the window: one entry.
        enqueue_external(&mut pending, vec![entry(1)], t0);
        enqueue_external(
            &mut pending,
            vec![entry(1)],
            t0 + std::time::Duration::from_secs(1),
        );
        assert_eq!(pending.len(), 1);
        // Past the window the same link is delivered again.
        enqueue_external(
            &mut pending,
            vec![entry(1)],
            t0 + std::time::Duration::from_secs(3),
        );
        assert_eq!(pending.len(), 2);
        // The bound keeps the newest entries.
        enqueue_external(
            &mut pending,
            (10..10 + MAX_EXTERNAL_PENDING + 2).map(entry).collect(),
            t0 + std::time::Duration::from_secs(4),
        );
        assert_eq!(pending.len(), MAX_EXTERNAL_PENDING);
        assert_eq!(pending[0].0.path, "sftp://h.example/12");
        // The partition keeps every normal file beside external entries.
        let mixed = vec![
            entry(99),
            OpenRequest {
                kind: OpenKind::Local,
                path: "/f".into(),
                ..Default::default()
            },
        ];
        let (external, normal) = partition_external(mixed);
        assert_eq!(external.len(), 1);
        assert_eq!(normal.len(), 1);
        assert_eq!(normal[0].path, "/f");
    }
}
