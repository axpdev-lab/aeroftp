// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Import server profiles from lftp bookmarks.
//!
//! Parses lftp's `bookmarks` file (`~/.local/share/lftp/bookmarks`, legacy
//! `~/.lftp/bookmarks`). Each line is `name<whitespace/TAB>url` where the URL is
//! an lftp connection URL:
//! `proto://[user[:password]@]host[:port][/path]`. lftp may embed the password
//! directly in the bookmark URL, plain or percent-encoded. We decode it and
//! store it in our AES-256-GCM vault, which is a security upgrade over lftp's
//! plaintext-in-file storage.
//!
//! Scope note: lftp also supports an `rc` file (`~/.lftp/rc`,
//! `~/.config/lftp/rc`) with `open ...`/`bookmark add` directives. The `rc`
//! grammar is a full scripting surface (conditionals, includes, aliases,
//! per-command settings) and parsing it faithfully is fragile and out of scope
//! for v1. Only the `bookmarks` file is parsed here; `rc` is documented as
//! best-effort-not-implemented intentionally to avoid mis-parsing.
//!
//! Secret policy (APPENDIX-BRIDGE section 1):
//!
//! | Case | lftp form | Bridge policy |
//! |---|---|---|
//! | Secret in file (plain/obfuscated) | password in bookmark URL | decode, store in AES-256-GCM vault |
//! | Reversible obfuscation | n/a (lftp does not obfuscate) | n/a |
//! | Secret in OS keychain | n/a | n/a |
//! | OAuth token | n/a (lftp has no OAuth backends we map) | n/a |
//! | SSH key referenced | sftp without password | credential=None, has_stored_credential=Some(false) |

use crate::profile_export::ServerProfileExport;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// ============ URL percent-decoding ============

/// Parse a single hex character to its numeric value (0-15).
fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'F' => Some(c - b'A' + 10),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// Decode percent-encoded byte sequences (`%20` -> space, `%C3%A4` -> a-umlaut).
/// Multi-byte UTF-8 sequences are reassembled correctly. Mirrors the local
/// `url_decode` in `winscp_import.rs`.
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut decoded_bytes = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                decoded_bytes.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        decoded_bytes.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded_bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Percent-encode a string for safe placement inside an lftp URL userinfo or
/// path segment. RFC 3986 unreserved characters pass through; everything else
/// is `%XX`. Used by the exporter so passwords round-trip through the URL.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// A folder path for an lftp URL: each segment percent-encoded
/// ([`url_encode`]), the slashes between them kept. The importer decodes the
/// path whole (`url_decode`), so a folder named `a%2Fb` or `a b` comes back as
/// itself and not as another folder.
fn url_encode_path(path: &str) -> String {
    path.split('/')
        .map(url_encode)
        .collect::<Vec<_>>()
        .join("/")
}

// ============ Bookmark URL parsing ============

struct MappedProfile {
    protocol: String,
    host: String,
    port: u32,
    /// Whether the URL names the port (`:22` too): lftp then gives ssh
    /// `-p`, and otherwise ssh's config picks it.
    port_named: bool,
    username: String,
    password: Option<String>,
    initial_path: Option<String>,
}

/// Map an lftp URL scheme to (AeroFTP protocol, default port).
///
/// lftp schemes seen in bookmarks: ftp, ftps, sftp, fish, http, https.
/// `fish` is SSH-tunnelled file access -> sftp. `http`/`https` -> webdav.
fn map_scheme(scheme: &str) -> Option<(&'static str, u32)> {
    match scheme.to_lowercase().as_str() {
        "ftp" => Some(("ftp", 21)),
        "ftps" => Some(("ftps", 990)),
        "sftp" | "fish" => Some(("sftp", 22)),
        "http" => Some(("webdav", 80)),
        "https" => Some(("webdav", 443)),
        _ => None,
    }
}

/// Whether the decoded `host` of a bookmark is a host name or an IPv6
/// address: [`lftp_host`] accepts it, the way the export writes one back.
/// The refusal is the skip reason the import shows: not the host itself,
/// which, decoded, may hold a credential written in the wrong field.
fn host_reads_back(host: &str) -> Result<(), String> {
    lftp_host(host).map(drop).map_err(|reason| {
        let reason = reason
            .strip_suffix("; correct the profile and export again")
            .unwrap_or(&reason);
        format!("bookmark host refused: {reason}")
    })
}

/// The skip reason for a bookmark whose port is not a port number: read as
/// the default port, it would open another service of the host.
const BAD_BOOKMARK_PORT: &str = "malformed bookmark URL (its port is not a port number)";

/// A bookmark's port: digits only, 1 to 65535.
fn bookmark_port(port: &str) -> Option<u32> {
    port.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| port.parse::<u32>().ok())
        .flatten()
        .filter(|port| (1..=65535).contains(port))
}

/// Parse a single lftp bookmark URL into a mapped profile.
///
/// Grammar: `proto://[user[:password]@]host[:port][/path]`. The userinfo and
/// path segments may be percent-encoded. Returns the skip reason for a URL
/// with no scheme, an unsupported scheme, a missing host or a host that is
/// not a host name.
fn parse_bookmark_url(url: &str) -> Result<MappedProfile, String> {
    let (scheme, rest) = url
        .split_once("://")
        .filter(|(scheme, _)| !scheme.is_empty())
        .ok_or_else(|| "malformed bookmark URL (no scheme)".to_string())?;
    let (protocol, default_port) =
        map_scheme(scheme).ok_or_else(|| format!("unsupported lftp scheme: {}", scheme))?;
    // lftp gives an SFTP or FISH port to ssh as written (`-p`), which reads
    // it as ssh does (`+2222`, a service name); its own clients take digits.
    let read_port = |port: &str| {
        if protocol == "sftp" {
            crate::ssh_config_import::ssh_command_line_port(port)
        } else {
            bookmark_port(port)
        }
        .ok_or_else(|| BAD_BOOKMARK_PORT.to_string())
    };

    // Split optional userinfo from `host[:port]/path`. lftp uses the last '@'
    // before the first '/' as the userinfo delimiter so a password containing
    // an unencoded '@' (rare but legal) still splits at the right place.
    let (authority, path_part) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    // lftp drops one `:` that ends the authority (`host:/path`).
    let authority = authority.strip_suffix(':').unwrap_or(authority);

    let (userinfo, hostport) = match authority.rfind('@') {
        Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
        None => (None, authority),
    };

    let (username, password) = match userinfo {
        Some(ui) => match ui.split_once(':') {
            Some((u, p)) => (
                url_decode(u),
                if p.is_empty() {
                    None
                } else {
                    Some(url_decode(p))
                },
            ),
            None => (url_decode(ui), None),
        },
        None => (String::new(), None),
    };

    // host[:port] as lftp's `ParsedURL` reads it: a bracketed IPv6 literal
    // (`[::1]:port`) keeps its brackets here; unbracketed, a single `:` starts
    // the port and two or more make the whole of it the host (`::1`). lftp
    // percent-decodes the host, so a zone written `%25` is read as `%`.
    let (host, port) = if let Some(stripped) = hostport.strip_prefix('[') {
        // bracketed IPv6
        match stripped.split_once(']') {
            Some((h6, after)) => {
                match after.strip_prefix(':') {
                    // `]:2222:2223` is no port: refused, never the default.
                    Some(p) => (format!("[{}]", url_decode(h6)), Some(read_port(p)?)),
                    None if after.is_empty() => (format!("[{}]", url_decode(h6)), None),
                    // `[evil]h`: the host goes on past the bracket, and the
                    // host check below refuses it.
                    None => (url_decode(hostport), None),
                }
            }
            None => (url_decode(hostport), None),
        }
    } else if hostport.matches(':').count() > 1 {
        // An IPv6 address is stored in brackets, as the bracketed form is.
        let host = url_decode(hostport);
        let host = if crate::bridge_shared::is_ipv6_host_literal(&host) {
            format!("[{host}]")
        } else {
            host
        };
        (host, None)
    } else {
        match hostport.split_once(':') {
            Some((h, p)) => (url_decode(h), Some(read_port(p)?)),
            None => (url_decode(hostport), None),
        }
    };
    let port_named = port.is_some();
    let port = port.unwrap_or(default_port);

    if host.is_empty() {
        return Err("malformed bookmark URL (missing host)".to_string());
    }
    // lftp decodes the host before it resolves it, so `%40` is an `@` there:
    // a host that, decoded, holds a character that ends a URL's host is no
    // host name, and the WebDAV connection, which rebuilds a URL from it,
    // would read `good.example%40evil.example` as a user on `evil.example`.
    host_reads_back(&host)?;
    // lftp decodes the host before it reads it: `%3A%3A1` is the IPv6
    // address `::1`, stored in brackets as the bracketed form is.
    let host = if !host.starts_with('[') && crate::bridge_shared::is_ipv6_host_literal(&host) {
        format!("[{host}]")
    } else {
        host
    };
    // A cleartext WebDAV server keeps its scheme in `host` (the WebDAV
    // connection reads a URL there): off port 80 a bare host is taken as HTTPS.
    // The URL is built from the host read above, an IPv6 address in its
    // brackets (`http://2001:db8::1/` names no server), and the port.
    let host = if scheme.eq_ignore_ascii_case("http") {
        if port == 80 {
            format!("http://{host}")
        } else {
            format!("http://{host}:{port}")
        }
    } else {
        host
    };

    // The folder as written (#1449): its spaces are part of its name, and the
    // exporter writes them encoded, so nothing here trims them. lftp reads a
    // raw `/~` that starts the path (not `/%7E`) as the home folder, `~` or
    // `~/...` (url.cc: `if(scan[1]=='~') path.set(scan+1)`, before decoding),
    // which the SFTP and FTP connections place under the login folder as
    // lftp does; `/%7E/x` decodes to the absolute folder `/~/x`.
    // Over HTTP lftp's home is `/` (Http.cc `default_cwd="/"`), so `/~/x` is
    // `/x` and `/~` the root, and `/~name/x` is sent as written
    // (`Http::DirFile`): a WebDAV folder reads the same.
    let initial_path = if let Some(home_relative) = path_part
        .strip_prefix("/~")
        .filter(|rest| protocol != "webdav" || rest.is_empty() || rest.starts_with('/'))
    {
        if protocol == "webdav" {
            let p = url_decode(home_relative);
            (!p.is_empty() && p != "/").then_some(p)
        } else if !(home_relative.is_empty() || home_relative.starts_with('/')) {
            return Err("its folder starts with `~name`, another account's home folder, which lftp asks the server for and a profile cannot name; correct the bookmark and import again".to_string());
        } else {
            let p = url_decode(home_relative);
            (!p.is_empty() && p != "/").then(|| format!("~{p}"))
        }
    } else if matches!(protocol, "ftp" | "ftps")
        && !path_part.is_empty()
        && !path_part
            .get(1..4)
            .is_some_and(|p| p.eq_ignore_ascii_case("%2F"))
        && !(path_part
            .as_bytes()
            .get(1)
            .is_some_and(u8::is_ascii_alphabetic)
            && path_part.get(2..4) == Some(":/"))
    {
        // An FTP URL path is under the login folder (RFC 1738, which lftp
        // reads by default: url.cc puts `~` in front of it), and only
        // `/%2F...` is absolute; a Windows drive (`/C:/x`) is kept as it is.
        let p = url_decode(path_part);
        (p != "/").then(|| format!("~{p}"))
    } else if matches!(protocol, "ftp" | "ftps")
        && path_part
            .get(1..4)
            .is_some_and(|p| p.eq_ignore_ascii_case("%2F"))
    {
        // `/%2F...`: lftp takes the path after the first `/` (url.cc
        // `path.set(scan+1)`), which decodes to the absolute folder.
        Some(url_decode(&path_part[1..]))
    } else {
        let p = url_decode(path_part);
        if p.is_empty() || p == "/" {
            None
        } else {
            Some(p)
        }
    };

    Ok(MappedProfile {
        protocol: protocol.to_string(),
        host,
        port,
        port_named,
        username,
        password,
        initial_path,
    })
}

/// An SFTP or FISH bookmark as lftp opens it: lftp runs `ssh` for both
/// (`sftp:connect-program`, `ssh -a -x`), with `-l` and `-p` only for a user
/// and a port the URL names, so the server is the one ssh reads from the
/// account's ssh config for the host (`HostName`, `Port`, `User`,
/// `IdentityFile`). AeroFTP dials what the profile holds and reads no ssh
/// config, so the profile holds what ssh resolves, with the key file ssh
/// offers; a destination ssh reaches in a way AeroFTP does not (a jump
/// host, a `ProxyCommand`) or that is known only when ssh runs is the skip
/// reason. Other protocols pass as they are.
fn through_ssh(
    mut mapped: MappedProfile,
    ssh: &std::cell::OnceCell<crate::ssh_config_import::SshDestinations>,
) -> Result<(MappedProfile, Option<String>), String> {
    if mapped.protocol != "sftp" {
        return Ok((mapped, None));
    }
    // The ssh configs are read once for the import, at its first SFTP or
    // FISH bookmark.
    let ssh = ssh.get_or_init(crate::ssh_config_import::SshDestinations::load);
    let alias = mapped
        .host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&mapped.host);
    let user = (!mapped.username.is_empty()).then_some(mapped.username.as_str());
    let named = mapped.port_named.then_some(mapped.port);
    // A bookmark with a password signs in with it: the key file is not
    // read, so one AeroFTP cannot expand does not skip it.
    let dest = if mapped.password.is_some() {
        ssh.resolve_without_key(alias, user, named)
    } else {
        ssh.resolve(alias, user, named)
    }
    .map_err(|reason| {
        format!("lftp opens it through ssh, which reads the account's ssh config, and {reason}")
    })?;
    let key_file = dest
        .options
        .as_ref()
        .and_then(|o| o.get("private_key_path"))
        .and_then(|k| k.as_str())
        .map(str::to_string);
    mapped.host = if dest.host.contains(':') {
        format!("[{}]", dest.host)
    } else {
        dest.host
    };
    mapped.port = dest.port;
    mapped.username = dest.username;
    Ok((mapped, key_file))
}

/// Parse an lftp `bookmarks` file into `name -> url` pairs, preserving file
/// order is not required (results are keyed by name like the rclone parser).
/// Each line is `name<TAB or spaces>url`. Lines without a separable URL are
/// returned with an empty URL so the caller can record the skip reason.
fn parse_bookmarks(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Name and URL are separated by the first run of whitespace (lftp
        // writes a single space, but a TAB or multiple spaces are tolerated).
        match line.split_once(char::is_whitespace) {
            Some((name, rest)) => {
                let name = name.trim().to_string();
                let url = rest.trim().to_string();
                if !name.is_empty() {
                    out.push((name, url));
                }
            }
            None => {
                // A bare token with no URL: keep it so it is reported skipped.
                out.push((line.to_string(), String::new()));
            }
        }
    }
    out
}

// ============ Default config path detection ============

/// Returns the default lftp `bookmarks` path for the current platform.
///
/// Chain: `$XDG_DATA_HOME/lftp/bookmarks` -> `$HOME/.local/share/lftp/bookmarks`
/// -> legacy `$HOME/.lftp/bookmarks`. lftp has no dedicated env var pointing at
/// the bookmarks file. Windows has no canonical lftp install location, so this
/// returns `None` there (the user browses to an exported file).
pub fn default_lftp_config_path() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                let path = PathBuf::from(xdg).join("lftp").join("bookmarks");
                if path.exists() {
                    return Some(path);
                }
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                let xdg_default = PathBuf::from(&home)
                    .join(".local")
                    .join("share")
                    .join("lftp")
                    .join("bookmarks");
                if xdg_default.exists() {
                    return Some(xdg_default);
                }
                let legacy = PathBuf::from(&home).join(".lftp").join("bookmarks");
                if legacy.exists() {
                    return Some(legacy);
                }
            }
        }
        None
    }

    #[cfg(not(unix))]
    {
        None
    }
}

// ============ Public API ============

/// Result of importing lftp bookmarks.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LftpImportResult {
    pub servers: Vec<ServerProfileExport>,
    pub skipped: Vec<LftpSkippedRemote>,
    pub source_path: String,
    pub total_remotes: usize,
}

/// A bookmark that was skipped (unsupported scheme or malformed line).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LftpSkippedRemote {
    pub name: String,
    pub kind: String,
    pub reason: String,
}

/// Maximum number of bookmarks to parse (defense against crafted files).
const MAX_BOOKMARKS: usize = 10_000;

/// Import all supported bookmarks from an lftp `bookmarks` file.
pub fn import_lftp(path: &Path) -> Result<LftpImportResult, String> {
    let content =
        std::fs::read_to_string(path).map_err(|e| format!("Read lftp bookmarks: {}", e))?;

    let entries = parse_bookmarks(&content);
    let total_remotes = entries.len().min(MAX_BOOKMARKS);
    let mut servers = Vec::new();
    let mut skipped = Vec::new();
    let ssh = std::cell::OnceCell::new();

    for (name, url) in entries.into_iter().take(MAX_BOOKMARKS) {
        // Record the scheme (best-effort) for the skipped "kind" field.
        let scheme = url
            .split_once("://")
            .map(|(s, _)| s.to_string())
            .unwrap_or_default();

        if url.is_empty() {
            skipped.push(LftpSkippedRemote {
                name,
                kind: String::new(),
                reason: "no URL on bookmark line".to_string(),
            });
            continue;
        }

        match parse_bookmark_url(&url).and_then(|mapped| through_ssh(mapped, &ssh)) {
            Ok((mapped, key_file)) => {
                let id = format!(
                    "lftp-{}-{}",
                    name.to_lowercase().replace(' ', "-"),
                    &crate::bridge_shared::uuid_v4()[..8]
                );

                let has_stored_credential = if mapped.password.is_some() {
                    None
                } else {
                    // No password embedded: the user must re-enter it (sftp
                    // key auth or interactive prompt). Signal it explicitly.
                    Some(false)
                };

                servers.push(ServerProfileExport {
                    id,
                    name: name.clone(),
                    host: mapped.host,
                    port: mapped.port,
                    username: mapped.username,
                    protocol: Some(mapped.protocol),
                    initial_path: mapped.initial_path,
                    local_initial_path: None,
                    color: None,
                    last_connected: None,
                    // The key file ssh offers for this host, by path: no
                    // key bytes. A bookmark with a password keeps password
                    // login: ssh offers the key and falls back to the
                    // password, but a profile with a key signs in with the
                    // key only, so a key the server refuses (or a missing
                    // one) would hide the password that works.
                    options: key_file
                        .filter(|_| mapped.password.is_none())
                        .map(|key| serde_json::json!({ "private_key_path": key })),
                    provider_id: None,
                    credential: mapped.password,
                    has_stored_credential,
                    public_url_base: None,
                    ..Default::default()
                });
            }
            Err(reason) => {
                skipped.push(LftpSkippedRemote {
                    name,
                    kind: scheme,
                    reason,
                });
            }
        }
    }

    Ok(LftpImportResult {
        servers,
        skipped,
        source_path: path.display().to_string(),
        total_remotes,
    })
}

// ============ Export to lftp bookmarks ============

/// A server profile to export as an lftp bookmark.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LftpExportServer {
    /// The profile's id: the key of its secret in the passwords map
    /// ([`crate::bridge_shared::export_secret`]).
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u32,
    pub username: String,
    pub protocol: Option<String>,
    pub options: Option<serde_json::Value>,
    pub provider_id: Option<String>,
    pub initial_path: Option<String>,
}

/// Map an AeroFTP protocol back to an lftp URL scheme.
fn protocol_to_scheme(protocol: &str) -> Option<&'static str> {
    match protocol {
        "ftp" => Some("ftp"),
        "ftps" => Some("ftps"),
        "sftp" => Some("sftp"),
        "webdav" => Some("https"),
        _ => None,
    }
}

/// Export AeroFTP server profiles to an lftp `bookmarks` file.
///
/// Each line is `name url` with the password percent-encoded back into the URL
/// when present. The file carries secrets, so it is written atomically with
/// mode `0600` on unix (`atomic_write_600`).
///
/// A WebDAV bookmark is the server URL the connection uses
/// ([`crate::bridge_shared::resolve_export_endpoint`]), path included. For FTP
/// the scheme follows the profile's TLS mode: lftp's `ftps://` is implicit
/// TLS, so an explicit-TLS profile is written as `ftp://`, on which lftp
/// negotiates `AUTH TLS` by default (`ftp:ssl-allow`); a bookmark cannot
/// carry `ftp:ssl-force`, which the header comment of the file points out.
/// Bookmark name: lftp uses the first whitespace as the name/url delimiter,
/// so a name with whitespace would corrupt the line. Collapse internal
/// whitespace to '_' to keep the bookmark parseable.
fn lftp_bookmark_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_whitespace() { '_' } else { c })
        .filter(|c| *c != '\n' && *c != '\r')
        .collect()
}

/// The reason an lftp export skips a WebDAV endpoint whose own path holds an
/// encoded `/`: lftp's bookmark cannot keep it apart from a separator.
pub const LFTP_ENCODED_SLASH_ENDPOINT: &str =
    "WebDAV endpoint path contains an encoded slash (%2F) that an lftp bookmark cannot keep";

/// A bookmark URL's host as lftp reads it back: one word on its line, with
/// no character that ends lftp's host early (it splits the user at the last
/// `@` and the port at a `:`, see [`crate::bridge_shared::url_authority_host`]).
/// An IPv6 address goes in brackets; lftp percent-decodes the host, so a zone's
/// `%` is written `%25`.
///
/// lftp opens a bookmark by running `open -B <url>` through its own command
/// parser (`cmd_open` in src/commands.cc appends the value unquoted), so a
/// host name is also held to the characters of a host name: ASCII or
/// non-ASCII letters and digits, `-`, `.` and `_`, not starting with `-`.
/// A `;` would end the `open` and run what follows (`!cmd` in the shell).
fn lftp_host(host: &str) -> Result<String, String> {
    Ok(match crate::bridge_shared::url_authority_host(host)? {
        crate::bridge_shared::UrlAuthorityHost::Name(name) => {
            if let Some(c) = name
                .chars()
                .find(|c| !(c.is_alphanumeric() || matches!(c, '-' | '.' | '_')))
            {
                return Err(format!(
                    "its host holds {c:?}, which lftp reads as command syntax when it opens the bookmark, so the bookmark could run a command; correct the profile and export again"
                ));
            }
            if name.starts_with('-') {
                return Err(
                    "its host holds a leading '-', which no host name starts with; correct the profile and export again"
                        .into(),
                );
            }
            name
        }
        crate::bridge_shared::UrlAuthorityHost::Ipv6(addr) => {
            format!("[{}]", addr.replace('%', "%25"))
        }
    })
}

/// The first character of a WebDAV endpoint's URL path that lftp's command
/// parser would read as syntax. The URL parser keeps `;`, `!`, `&`, `'`, `(`,
/// `$` and the like raw in a path, and lftp opens a bookmark through that
/// parser (`open -B <url>`, see [`lftp_host`]), where a `;` ends the `open`
/// and runs what follows. Written encoded (`%3B`), the path could name
/// another collection on a server that routes the two apart (`/dav;v=2`), so
/// such an endpoint is not exported at all.
fn lftp_endpoint_path_syntax(path: &str) -> Option<char> {
    path.chars().find(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(
                c,
                ';' | '&' | '|' | '>' | '<' | '"' | '\'' | '\\' | '`' | '$' | '(' | ')' | '!' | '#'
            )
    })
}

pub fn export_lftp(
    servers: &[LftpExportServer],
    passwords: &HashMap<String, String>,
    out: &Path,
) -> Result<crate::bridge_shared::BridgeExportOutcome, String> {
    let mut body = String::from(
        "# lftp bookmarks exported by AeroFTP - https://aeroftp.app\n\
         # Explicit-TLS FTP servers are ftp:// entries: add `set ftp:ssl-force true`\n\
         # to ~/.lftprc to refuse a cleartext fallback.\n",
    );
    let mut outcome = crate::bridge_shared::BridgeExportOutcome::default();
    // lftp opens a bookmark by name, so a second one of a name is never opened.
    let mut names = crate::bridge_shared::ExportEntryNames::exact(
        servers.iter().map(|s| lftp_bookmark_name(&s.name)),
    );
    // Read once for the whole export, and only when a profile runs ssh.
    let mut ssh: Option<crate::ssh_config_import::SshDestinations> = None;

    for server in servers {
        let proto = server.protocol.as_deref().unwrap_or("ftp");
        let Some(mut scheme) = protocol_to_scheme(proto) else {
            outcome.skip(
                &server.name,
                format!("protocol {proto} has no lftp URL form"),
            );
            continue;
        };
        // A port past 65535 names no service: the bookmark would never
        // open, and AeroFTP's import refuses it.
        if server.port > 65535 {
            outcome.skip(
                &server.name,
                "its port is past 65535, which names no service, so it has no lftp bookmark",
            );
            continue;
        }
        if proto == "ftps" || proto == "ftp" {
            scheme =
                match crate::bridge_shared::ftp_tls_mode_for_export(proto, server.options.as_ref())
                {
                    Some("implicit") => "ftps",
                    _ => "ftp",
                };
        }
        let endpoint = match crate::bridge_shared::resolve_export_endpoint(
            proto,
            &server.host,
            server.port,
            &server.username,
            server.options.as_ref(),
            server.provider_id.as_deref(),
        ) {
            Ok(e) => e,
            Err(reason) => {
                outcome.skip(&server.name, reason);
                continue;
            }
        };
        if let Some(ep) = &endpoint {
            // The importer decodes the bookmark's whole path once into one
            // start folder: an encoded `/` inside a segment of the endpoint's
            // own path would come back as a separator, another collection.
            if ep.path.to_ascii_lowercase().contains("%2f") {
                outcome.skip(&server.name, LFTP_ENCODED_SLASH_ENDPOINT);
                continue;
            }
            if let Some(c) = lftp_endpoint_path_syntax(&ep.path) {
                outcome.skip(
                    &server.name,
                    format!("its WebDAV endpoint path holds {c:?}, which lftp reads as command syntax when it opens the bookmark, and written encoded it could name another collection, so it has no lftp bookmark"),
                );
                continue;
            }
            scheme = ep.scheme;
        }

        let safe_name = lftp_bookmark_name(&server.name);
        if safe_name.is_empty() {
            outcome.skip(&server.name, "empty bookmark name");
            continue;
        }
        // The host is the one part of the URL written as it is (the user,
        // the secret and the folder are percent-encoded, a WebDAV endpoint
        // is rebuilt from a parsed URL). A line break in it would add
        // bookmarks of its own, a space would end the URL early, and an `@`
        // or a `/` would make lftp open another server.
        // The name keeps no control character either: the bookmark name
        // turns whitespace into `_`, and nothing else.
        // A WebDAV endpoint's host is the parsed URL's, which keeps a `;` or
        // a `!` (WHATWG forbids neither in a host): held to the same rule.
        let host = crate::bridge_shared::export_line_value("name", &server.name).and_then(|()| {
            lftp_host(
                endpoint
                    .as_ref()
                    .map_or(server.host.as_str(), |ep| ep.host.as_str()),
            )
        });
        let host = match host {
            Ok(host) => host,
            Err(reason) => {
                outcome.skip(&server.name, reason);
                continue;
            }
        };
        // lftp's sftp runs ssh, which reads the account's ssh config; the
        // bookmark names the profile's port (none for 0), given as `-p`.
        if scheme == "sftp" {
            let reached = ssh
                .get_or_insert_with(crate::ssh_config_import::SshDestinations::load)
                .reaches_the_profile(
                    &server.host,
                    (!server.username.is_empty()).then_some(server.username.as_str()),
                    (server.port != 0).then_some(server.port),
                );
            if let Err(reason) = reached {
                outcome.skip(&server.name, reason);
                continue;
            }
        }
        let safe_name = names.claim(&safe_name);

        let mut url = String::from(scheme);
        url.push_str("://");

        let password = crate::bridge_shared::export_secret(passwords, &server.id);
        if !server.username.is_empty() {
            url.push_str(&url_encode(&server.username));
            if let Some(pw) = password {
                url.push(':');
                url.push_str(&url_encode(pw));
            }
            url.push('@');
        }

        let start = server
            .initial_path
            .as_deref()
            .filter(|p| !p.is_empty() && *p != "/");
        if let Some(ep) = &endpoint {
            // WebDAV: the URL's own authority and path, then the start folder.
            url.push_str(&host);
            if let Some(port) = ep.port {
                url.push_str(&format!(":{port}"));
            }
            // The endpoint's own path is already a URL path (`/my%20dav` is the
            // folder `my dav`): its escapes are kept, while the folder, a
            // decoded name, is encoded. The importer decodes the whole path
            // once into one decoded start folder, which the WebDAV connect
            // encodes again when it requests it.
            url.push_str(&ep.path);
            url.push('/');
            if let Some(path) = start {
                let encoded = url_encode_path(path.trim_start_matches('/'));
                // A `~` right after the first `/` would be lftp's home folder.
                match encoded.strip_prefix('~').filter(|_| ep.path.is_empty()) {
                    Some(rest) => url.push_str(&format!("%7E{rest}")),
                    None => url.push_str(&encoded),
                }
            }
        } else {
            url.push_str(&host);

            // Only emit a port when it differs from the scheme default so the
            // bookmark stays clean and round-trips to the same parsed port.
            // An SFTP port, 22 too, is always written: lftp gives ssh `-p`
            // only for a port the URL names, and without it ssh's config
            // picks the port, which can be another server's. A profile with
            // no port (0) names none, and ssh's config picks it, as it does
            // for AeroFTP's own import of the bookmark.
            let default_port = match scheme {
                "ftp" => 21,
                "ftps" => 990,
                "sftp" => 0,
                "http" => 80,
                _ => 443,
            };
            if server.port != 0 && server.port != default_port {
                url.push_str(&format!(":{}", server.port));
            }

            // lftp reads a raw `/~` that starts the path as the home folder:
            // a start folder under the login folder (`~/x`, or relative `x`)
            // is written so, and an absolute folder named `~` is escaped
            // (`/%7E/x`), which lftp decodes to the folder itself.
            if let Some(path) = server.initial_path.as_deref().filter(|p| !p.is_empty()) {
                if let (Some(absolute), "ftp" | "ftps") = (path.strip_prefix('/'), scheme) {
                    // An FTP URL path is under the login folder for lftp
                    // (RFC 1738): an absolute folder is `/%2F...`.
                    url.push_str("/%2F");
                    url.push_str(&url_encode_path(absolute));
                } else if let Some(absolute) = path.strip_prefix('/') {
                    url.push('/');
                    let encoded = url_encode_path(absolute);
                    match encoded.strip_prefix('~') {
                        Some(rest) => url.push_str(&format!("%7E{rest}")),
                        None => url.push_str(&encoded),
                    }
                } else if path == "~" || path.starts_with("~/") {
                    url.push_str("/~");
                    url.push_str(&url_encode_path(&path[1..]));
                } else {
                    url.push_str("/~/");
                    url.push_str(&url_encode_path(path));
                }
            }
        }

        body.push_str(&format!("{} {}\n", safe_name, url));
        outcome.exported += 1;
    }

    crate::bridge_shared::write_export(outcome.exported, out, body.as_bytes())?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = "\
# lftp bookmarks
prod-ftp ftp://deploy:s3cr%40t@ftp.example.com:2121/var/www
nas-sftp sftp://admin@192.168.1.10:22/srv/share
cloud-dav https://user:pw123@dav.example.com/remote.php/dav
broken-line not-a-url-without-scheme
mystery gopher://old.example.com/0/
";

    #[test]
    fn test_parse_bookmarks_fixture() {
        let entries = parse_bookmarks(FIXTURE);
        // 4 well-formed lines + 1 "broken-line" + 1 "mystery"
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].0, "prod-ftp");
        assert_eq!(
            entries[0].1,
            "ftp://deploy:s3cr%40t@ftp.example.com:2121/var/www"
        );
        assert_eq!(entries[3].0, "broken-line");
        assert_eq!(entries[3].1, "not-a-url-without-scheme");
    }

    #[test]
    fn test_parse_bookmark_url_ftp_with_userpass() {
        let m = parse_bookmark_url("ftp://deploy:s3cr%40t@ftp.example.com:2121/var/www")
            .expect("ftp url should parse");
        assert_eq!(m.protocol, "ftp");
        assert_eq!(m.host, "ftp.example.com");
        assert_eq!(m.port, 2121);
        assert_eq!(m.username, "deploy");
        // %40 percent-decodes to '@' inside the password
        assert_eq!(m.password.as_deref(), Some("s3cr@t"));
        assert_eq!(m.initial_path.as_deref(), Some("~/var/www"));
    }

    #[test]
    fn test_parse_bookmark_url_sftp_no_password() {
        let m = parse_bookmark_url("sftp://admin@192.168.1.10:22/srv/share")
            .expect("sftp url should parse");
        assert_eq!(m.protocol, "sftp");
        assert_eq!(m.host, "192.168.1.10");
        assert_eq!(m.port, 22);
        assert_eq!(m.username, "admin");
        assert!(m.password.is_none());
    }

    #[test]
    fn test_parse_bookmark_url_https_to_webdav() {
        let m = parse_bookmark_url("https://user:pw123@dav.example.com/remote.php/dav")
            .expect("https url should parse");
        assert_eq!(m.protocol, "webdav");
        assert_eq!(m.host, "dav.example.com");
        assert_eq!(m.port, 443);
        assert_eq!(m.username, "user");
        assert_eq!(m.password.as_deref(), Some("pw123"));
    }

    #[test]
    fn test_parse_bookmark_url_fish_maps_sftp() {
        let m = parse_bookmark_url("fish://root@nas.local").expect("fish url should parse");
        assert_eq!(m.protocol, "sftp");
        assert_eq!(m.port, 22);
        assert_eq!(m.username, "root");
    }

    #[test]
    fn test_parse_bookmark_url_unsupported_scheme() {
        assert_eq!(
            parse_bookmark_url("gopher://old.example.com/0/")
                .err()
                .as_deref(),
            Some("unsupported lftp scheme: gopher")
        );
        for url in ["not-a-url-without-scheme", "://host/"] {
            assert_eq!(
                parse_bookmark_url(url).err().as_deref(),
                Some("malformed bookmark URL (no scheme)"),
                "{url}"
            );
        }
        assert_eq!(
            parse_bookmark_url("sftp://u@/srv").err().as_deref(),
            Some("malformed bookmark URL (missing host)")
        );
    }

    #[test]
    fn test_full_import_secret_policy() {
        use std::io::Write;
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-lftp-{}.bookmarks",
            crate::bridge_shared::uuid_v4()
        ));
        {
            let mut f = std::fs::File::create(&tmp).unwrap();
            f.write_all(FIXTURE.as_bytes()).unwrap();
        }
        let result = import_lftp(&tmp).expect("should import");
        std::fs::remove_file(&tmp).ok();

        // 3 mapped (ftp, sftp, https) + 2 skipped (broken-line, gopher)
        assert_eq!(result.servers.len(), 3);
        assert_eq!(result.skipped.len(), 2);

        // Embedded password -> credential populated.
        let ftp = result
            .servers
            .iter()
            .find(|s| s.name == "prod-ftp")
            .unwrap();
        assert_eq!(ftp.protocol.as_deref(), Some("ftp"));
        assert_eq!(ftp.credential.as_deref(), Some("s3cr@t"));
        assert_eq!(ftp.has_stored_credential, None);

        // No embedded password -> credential None + has_stored_credential false.
        let sftp = result
            .servers
            .iter()
            .find(|s| s.name == "nas-sftp")
            .unwrap();
        assert!(sftp.credential.is_none());
        assert_eq!(sftp.has_stored_credential, Some(false));

        // Skipped reasons.
        let unsupported = result.skipped.iter().find(|s| s.name == "mystery").unwrap();
        assert!(unsupported.reason.contains("unsupported lftp scheme"));
        let malformed = result
            .skipped
            .iter()
            .find(|s| s.name == "broken-line")
            .unwrap();
        assert!(malformed.reason.contains("no scheme"));
    }

    /// The start folder is written percent-encoded per segment, the slashes
    /// kept, and the importer decodes it: a folder whose name holds `%2F`,
    /// `%25`, a space or `#`, or starts or ends in a space, reopens as itself,
    /// on FTP and on WebDAV.
    /// lftp reads a raw `/~` that starts the path as the home folder and
    /// `/%7E` as the folder named `~`: the import keeps each as lftp reads it,
    /// and the export writes each so lftp reads the folder the profile names.
    #[test]
    fn a_home_folder_bookmark_is_read_and_written_as_lftp_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        std::fs::write(
            &path,
            "a sftp://u@nas.example/~/repo\nb sftp://u@nas.example/%7E/repo\nc ftp://u@ftp.example/~\nd sftp://u@nas.example/~bob/x\ne https://dav.example/~/x\nf ftp://u@ftp.example/~/my%20docs\ng https://dav.example/~bob/files\nh https://dav.example/~\n",
        )
        .unwrap();
        let result = import_lftp(&path).unwrap();
        let folder = |name: &str| {
            result
                .servers
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.initial_path.clone())
        };
        assert_eq!(folder("a"), Some(Some("~/repo".to_string())));
        assert_eq!(folder("b"), Some(Some("/~/repo".to_string())));
        assert_eq!(folder("c"), Some(None));
        assert_eq!(folder("f"), Some(Some("~/my docs".to_string())));
        // Over HTTP lftp's home is `/`: `/~/x` is `/x`, `/~` the root, and
        // `/~bob/files` is sent as written (Http.cc `DirFile`).
        assert_eq!(folder("e"), Some(Some("/x".to_string())));
        assert_eq!(folder("g"), Some(Some("/~bob/files".to_string())));
        assert_eq!(folder("h"), Some(None));
        let skip = result.skipped.iter().find(|s| s.name == "d").unwrap();
        assert!(skip.reason.contains("`~name`"), "{}", skip.reason);
        // Export: home-relative and relative folders as `/~/...`, an
        // absolute `~` folder escaped, and each read back as it was.
        let server = |id: &str, protocol: &str, host: &str, folder: &str| LftpExportServer {
            id: id.to_string(),
            name: id.to_string(),
            host: host.to_string(),
            port: 0,
            username: "u".to_string(),
            protocol: Some(protocol.to_string()),
            options: None,
            provider_id: None,
            initial_path: Some(folder.to_string()),
        };
        let servers = vec![
            server("home", "sftp", "nas.example", "~/repo"),
            server("rel", "ftp", "ftp.example", "repo"),
            server("abs", "sftp", "nas.example", "/~/repo"),
            server("tilde", "ftp", "ftp.example", "~"),
            server("dav", "webdav", "https://dav.example", "~x"),
        ];
        let out = dir.path().join("exported");
        let exported = export_lftp(&servers, &HashMap::new(), &out).unwrap();
        assert_eq!(exported.exported, 5, "{:?}", exported.skipped);
        let written = std::fs::read_to_string(&out).unwrap();
        for line in [
            "home sftp://u@nas.example/~/repo\n",
            "rel ftp://u@ftp.example/~/repo\n",
            "abs sftp://u@nas.example/%7E/repo\n",
            "tilde ftp://u@ftp.example/~\n",
            "dav https://u@dav.example/%7Ex\n",
        ] {
            assert!(written.contains(line), "{line:?} in\n{written}");
        }
        let back = import_lftp(&out).unwrap();
        let folder = |name: &str| {
            back.servers
                .iter()
                .find(|s| s.name == name)
                .and_then(|s| s.initial_path.clone())
        };
        assert_eq!(folder("home").as_deref(), Some("~/repo"));
        assert_eq!(folder("rel").as_deref(), Some("~/repo"));
        assert_eq!(folder("abs").as_deref(), Some("/~/repo"));
        assert_eq!(folder("tilde"), None);
        // WebDAV reads a start folder under its root with or without its `/`.
        assert_eq!(folder("dav").as_deref(), Some("/~x"));
    }

    /// lftp reads an FTP URL path under the login folder (RFC 1738, its
    /// default) and only `/%2F...` as absolute; the import reads each so and
    /// the export writes an absolute folder as `/%2F...`. SFTP keeps `/x`.
    #[test]
    fn an_ftp_bookmark_folder_is_read_under_the_login_folder_as_lftp_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        std::fs::write(
            &path,
            "a ftp://u@ftp.example/docs\nb ftp://u@ftp.example/%2Fdocs\nc ftps://u@ftp.example/%2fsrv/x\nd ftp://u@ftp.example/\ne sftp://u@nas.example/docs\n",
        )
        .unwrap();
        let result = import_lftp(&path).unwrap();
        let folder = |name: &str| {
            result
                .servers
                .iter()
                .find(|s| s.name == name)
                .and_then(|s| s.initial_path.clone())
        };
        assert_eq!(folder("a").as_deref(), Some("~/docs"));
        assert_eq!(folder("b").as_deref(), Some("/docs"));
        assert_eq!(folder("c").as_deref(), Some("/srv/x"));
        assert_eq!(folder("d"), None);
        assert_eq!(folder("e").as_deref(), Some("/docs"));
        let server = |id: &str, protocol: &str, folder: &str| LftpExportServer {
            id: id.to_string(),
            name: id.to_string(),
            host: "ftp.example".to_string(),
            port: 0,
            username: "u".to_string(),
            protocol: Some(protocol.to_string()),
            options: None,
            provider_id: None,
            initial_path: Some(folder.to_string()),
        };
        let out = dir.path().join("exported");
        export_lftp(
            &[
                server("abs", "ftp", "/docs"),
                server("home", "ftp", "~/docs"),
                server("s", "sftp", "/docs"),
            ],
            &HashMap::new(),
            &out,
        )
        .unwrap();
        let written = std::fs::read_to_string(&out).unwrap();
        for line in [
            "abs ftp://u@ftp.example/%2Fdocs\n",
            "home ftp://u@ftp.example/~/docs\n",
            "s sftp://u@ftp.example/docs\n",
        ] {
            assert!(written.contains(line), "{line:?} in\n{written}");
        }
    }

    /// A bookmark with a password signs in with it, so a key file AeroFTP
    /// cannot expand (`%C`), or one a `Match` decided only when ssh runs may
    /// set, does not skip it; without a password the key is what the
    /// profile signs in with, and the bookmark is skipped. What decides the
    /// server (`HostName` under such a `Match`) still skips both.
    #[test]
    fn a_password_bookmark_is_not_held_to_a_key_file_it_does_not_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        std::fs::write(&path, "pw sftp://u:synthpw@nas/srv\nkey sftp://u@nas/srv\n").unwrap();
        let reasons = |result: &LftpImportResult| {
            result
                .skipped
                .iter()
                .map(|s| format!("{}: {}", s.name, s.reason))
                .collect::<Vec<_>>()
                .join(" | ")
        };
        for (config, key_reason) in [
            (
                "Host nas\n  HostName 10.0.0.5\n  IdentityFile /k/id_%C\n",
                "the ssh token %C",
            ),
            (
                "Host nas\n  HostName 10.0.0.5\n\nMatch exec true\n  IdentityFile /k/missing\n",
                "may set its `identityfile`",
            ),
        ] {
            let result = crate::ssh_config_import::test_ssh_config::with(config, || {
                import_lftp(&path).unwrap()
            });
            let pw = result.servers.iter().find(|s| s.name == "pw");
            let pw = pw.unwrap_or_else(|| panic!("{config:?}: {}", reasons(&result)));
            assert_eq!(pw.host, "10.0.0.5");
            assert!(pw.options.is_none());
            let key = result.skipped.iter().find(|s| s.name == "key");
            assert!(
                key.is_some_and(|s| s.reason.contains(key_reason)),
                "{config:?}: {}",
                reasons(&result)
            );
        }
        // The first value ssh obtains wins: a `Match` above the `Host` block
        // decides the server.
        let config = "Match exec true\n  HostName 10.0.0.9\n\nHost nas\n  HostName 10.0.0.5\n";
        let result =
            crate::ssh_config_import::test_ssh_config::with(config, || import_lftp(&path).unwrap());
        assert!(result.servers.is_empty(), "{}", reasons(&result));
        assert_eq!(result.skipped.len(), 2, "{}", reasons(&result));
    }

    #[test]
    fn a_start_folder_round_trips_through_its_percent_encoding() {
        for folder in ["/a%2Fb/50% off/c d#1", "/ docs ", "/docs /x"] {
            let server = |id: &str, protocol: &str, host: &str| LftpExportServer {
                id: id.to_string(),
                name: id.to_string(),
                host: host.to_string(),
                port: 0,
                username: "u".to_string(),
                protocol: Some(protocol.to_string()),
                options: None,
                provider_id: None,
                initial_path: Some(folder.to_string()),
            };
            let servers = vec![
                server("ftp-box", "ftp", "ftp.example.com"),
                server("dav-box", "webdav", "https://dav.example.com/dav"),
            ];
            let tmp = std::env::temp_dir().join(format!(
                "aeroftp-test-lftp-folder-{}.bookmarks",
                crate::bridge_shared::uuid_v4()
            ));
            let exported = export_lftp(&servers, &HashMap::new(), &tmp).expect("should export");
            assert_eq!(exported.exported, 2, "{:?}", exported.skipped);
            let written = std::fs::read_to_string(&tmp).unwrap();
            let result = import_lftp(&tmp).expect("should reimport");
            std::fs::remove_file(&tmp).ok();
            // No raw space in a URL: each bookmark line is `name url`.
            assert!(
                written
                    .lines()
                    .filter(|l| !l.starts_with('#'))
                    .all(|l| l.matches(' ').count() == 1),
                "{written}"
            );
            let ftp = result.servers.iter().find(|s| s.name == "ftp-box").unwrap();
            assert_eq!(ftp.initial_path.as_deref(), Some(folder), "{written}");
            // The WebDAV endpoint path (`/dav`) and the folder come back as one
            // path, as written.
            let dav = result.servers.iter().find(|s| s.name == "dav-box").unwrap();
            assert_eq!(
                dav.initial_path.as_deref(),
                Some(format!("/dav{folder}").as_str()),
                "{written}"
            );
        }
    }

    /// The bookmark reopens the same resource: the URL the WebDAV connect
    /// requests for the imported profile's start folder is the one it
    /// requests for the exported profile's, for endpoints whose own path
    /// holds escapes and folders whose names hold them. A segment that itself
    /// holds a slash (`/a%2Fb`) cannot survive (the bookmark is one path
    /// string, decoded whole), so its export is refused.
    #[test]
    fn a_webdav_bookmark_reopens_the_same_resource() {
        let request = |host: &str, port: u16, initial: Option<&str>| {
            crate::providers::WebDavProvider::start_folder_request_url(
                &crate::providers::ProviderConfig {
                    name: "dav".into(),
                    provider_type: crate::providers::ProviderType::WebDav,
                    host: host.into(),
                    port: (port != 0).then_some(port),
                    username: Some("u".into()),
                    password: None,
                    initial_path: initial.map(str::to_string),
                    extra: HashMap::new(),
                },
            )
        };
        let reopened = |base: &str, folder: &str| {
            let server = LftpExportServer {
                id: "dav".to_string(),
                name: "dav".to_string(),
                host: format!("https://dav.example.com{base}"),
                port: 0,
                username: "u".to_string(),
                protocol: Some("webdav".to_string()),
                options: None,
                provider_id: None,
                initial_path: Some(folder.to_string()),
            };
            let tmp = std::env::temp_dir().join(format!(
                "aeroftp-test-lftp-endpoint-{}.bookmarks",
                crate::bridge_shared::uuid_v4()
            ));
            let exported = export_lftp(&[server], &HashMap::new(), &tmp).expect("should export");
            assert_eq!(
                exported.exported, 1,
                "{base} {folder}: {:?}",
                exported.skipped
            );
            let written = std::fs::read_to_string(&tmp).unwrap();
            let result = import_lftp(&tmp).expect("should reimport");
            std::fs::remove_file(&tmp).ok();
            let dav = &result.servers[0];
            (
                request(&format!("https://dav.example.com{base}"), 0, Some(folder)),
                request(&dav.host, dav.port as u16, dav.initial_path.as_deref()),
                written,
            )
        };
        for base in ["/dav", "/my%20dav", "/50%25"] {
            for folder in ["/a%2Fb/50% off/c d#1", "/ docs ", "/docs /x"] {
                let (original, back, written) = reopened(base, folder);
                assert_eq!(back, original, "{base} {folder}: {written}");
            }
        }
        // A slash inside a segment of the endpoint's own path cannot be kept
        // (the import decodes the whole path once): the export refuses the
        // profile instead of writing a bookmark for another collection.
        for base in ["/a%2Fb", "/a%2fb"] {
            let server = LftpExportServer {
                id: "dav".into(),
                name: "dav".into(),
                host: format!("https://dav.example.com{base}"),
                port: 0,
                username: String::new(),
                protocol: Some("webdav".into()),
                options: None,
                provider_id: None,
                initial_path: Some("/docs".into()),
            };
            let tmp = std::env::temp_dir().join(format!(
                "aeroftp-test-lftp-encoded-slash-{}.bookmarks",
                crate::bridge_shared::uuid_v4()
            ));
            let exported = export_lftp(&[server], &HashMap::new(), &tmp).expect("should run");
            let written = std::fs::read_to_string(&tmp).unwrap_or_default();
            std::fs::remove_file(&tmp).ok();
            assert_eq!(exported.exported, 0, "{base}: {written}");
            assert_eq!(
                exported.skipped,
                vec![crate::bridge_shared::BridgeExportSkip {
                    name: "dav".to_string(),
                    reason: LFTP_ENCODED_SLASH_ENDPOINT.to_string(),
                }],
                "{base}"
            );
            assert!(!written.contains("dav.example.com"), "{written}");
        }
    }

    /// Raw whitespace around a bookmark line is not part of its URL: trailing
    /// spaces and a CRLF ending never reach the start folder, while spaces
    /// written encoded stay.
    #[test]
    fn raw_whitespace_around_a_bookmark_never_reaches_the_folder() {
        for (content, folder) in [
            // An FTP URL path is under the login folder (RFC 1738).
            ("nas ftp://u@ftp.example.com/docs   \n", "~/docs"),
            ("nas ftp://u@ftp.example.com/docs\r\n", "~/docs"),
            ("nas ftp://u@ftp.example.com/%20docs%20\r\n", "~/ docs "),
            ("nas ftp://u@ftp.example.com/%2Fdocs\r\n", "/docs"),
        ] {
            let tmp = std::env::temp_dir().join(format!(
                "aeroftp-test-lftp-raw-space-{}.bookmarks",
                crate::bridge_shared::uuid_v4()
            ));
            std::fs::write(&tmp, content).unwrap();
            let result = import_lftp(&tmp).expect("should import");
            std::fs::remove_file(&tmp).ok();
            assert_eq!(
                result.servers[0].initial_path.as_deref(),
                Some(folder),
                "{content:?}"
            );
        }
    }

    #[test]
    fn test_roundtrip_idempotence_with_password() {
        let servers = vec![
            LftpExportServer {
                id: "prod-ftp".to_string(),
                name: "prod-ftp".to_string(),
                host: "ftp.example.com".to_string(),
                port: 2121,
                username: "deploy".to_string(),
                protocol: Some("ftp".to_string()),
                options: None,
                provider_id: None,
                initial_path: Some("/var/www".to_string()),
            },
            LftpExportServer {
                id: "nas-sftp".to_string(),
                name: "nas-sftp".to_string(),
                host: "192.168.1.10".to_string(),
                port: 22,
                username: "admin".to_string(),
                protocol: Some("sftp".to_string()),
                options: None,
                provider_id: None,
                initial_path: None,
            },
        ];
        let mut passwords = HashMap::new();
        // Password with characters that MUST survive URL-encode round-trip.
        passwords.insert("prod-ftp".to_string(), "s3cr@t:/pass".to_string());

        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-lftp-export-{}.bookmarks",
            crate::bridge_shared::uuid_v4()
        ));
        let exported = export_lftp(&servers, &passwords, &tmp).expect("should export");
        assert_eq!(exported.exported, 2);
        assert!(exported.skipped.is_empty());

        let result = import_lftp(&tmp).expect("should reimport");
        std::fs::remove_file(&tmp).ok();

        assert_eq!(result.servers.len(), 2);

        let ftp = result
            .servers
            .iter()
            .find(|s| s.name == "prod-ftp")
            .unwrap();
        assert_eq!(ftp.protocol.as_deref(), Some("ftp"));
        assert_eq!(ftp.host, "ftp.example.com");
        assert_eq!(ftp.port, 2121);
        assert_eq!(ftp.username, "deploy");
        // The tricky password round-trips intact through percent-encoding.
        assert_eq!(ftp.credential.as_deref(), Some("s3cr@t:/pass"));
        assert_eq!(ftp.initial_path.as_deref(), Some("/var/www"));

        let sftp = result
            .servers
            .iter()
            .find(|s| s.name == "nas-sftp")
            .unwrap();
        assert_eq!(sftp.protocol.as_deref(), Some("sftp"));
        assert_eq!(sftp.host, "192.168.1.10");
        assert!(sftp.credential.is_none());
        assert_eq!(sftp.has_stored_credential, Some(false));
    }

    #[test]
    fn test_default_lftp_config_path_env_override() {
        // Build a temp HOME with a legacy ~/.lftp/bookmarks and verify the
        // chain resolves it, then verify XDG_DATA_HOME takes precedence.
        let base = std::env::temp_dir().join(format!(
            "aeroftp-lftp-pathtest-{}",
            crate::bridge_shared::uuid_v4()
        ));
        let home = base.join("home");
        let legacy_dir = home.join(".lftp");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(legacy_dir.join("bookmarks"), b"x ftp://h/").unwrap();

        let xdg = base.join("xdg");
        let xdg_lftp = xdg.join("lftp");
        std::fs::create_dir_all(&xdg_lftp).unwrap();
        std::fs::write(xdg_lftp.join("bookmarks"), b"y ftp://h/").unwrap();

        let _env = crate::test_env::lock();
        let prev_home = std::env::var("HOME").ok();
        let prev_xdg = std::env::var("XDG_DATA_HOME").ok();

        std::env::remove_var("XDG_DATA_HOME");
        std::env::set_var("HOME", &home);
        #[cfg(unix)]
        {
            let p = default_lftp_config_path().expect("legacy path should resolve");
            assert_eq!(p, legacy_dir.join("bookmarks"));
        }

        std::env::set_var("XDG_DATA_HOME", &xdg);
        #[cfg(unix)]
        {
            let p = default_lftp_config_path().expect("xdg path should resolve");
            assert_eq!(p, xdg_lftp.join("bookmarks"));
        }

        // Restore environment.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_DATA_HOME", v),
            None => std::env::remove_var("XDG_DATA_HOME"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_url_encode_decode_roundtrip() {
        for s in &[
            "plain",
            "a b@c",
            "s3cr@t:/pass",
            "unicode-\u{00e9}\u{00f1}",
            "%percent",
        ] {
            let enc = url_encode(s);
            assert_eq!(&url_decode(&enc), s, "roundtrip failed for {}", s);
        }
    }

    /// Two profiles of one name (a list saved before names were unique) were
    /// two bookmarks of one name, both with the second one's password, and
    /// lftp opens only one of them.
    #[test]
    fn two_profiles_of_one_name_export_as_two_bookmarks_each_with_its_own_password() {
        let (servers, passwords) = crate::bridge_shared::two_profiles_named_lab::<LftpExportServer>(
            serde_json::json!({"host": "a.example.com", "port": 22, "username": "u", "protocol": "sftp"}),
            serde_json::json!({"host": "b.example.com", "port": 22, "username": "u", "protocol": "sftp"}),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        let outcome = export_lftp(&servers, &passwords, &path).unwrap();
        assert_eq!(outcome.exported, 2, "{:?}", outcome.skipped);
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(
            body.contains("\nLab sftp://u:secret-a@a.example.com:22\n"),
            "{body}"
        );
        assert!(
            body.contains("\nLab-2 sftp://u:secret-b@b.example.com:22\n"),
            "{body}"
        );
    }

    /// Two names the bookmark rules map onto one (`my lab`, `my_lab`) are
    /// two bookmarks, not one written twice.
    #[test]
    fn names_that_become_one_bookmark_name_stay_two_bookmarks() {
        let servers: Vec<LftpExportServer> = [("id-1", "my lab", "a"), ("id-2", "my_lab", "b")]
            .into_iter()
            .map(|(id, name, host)| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "name": name, "host": format!("{host}.example.com"),
                    "port": 22, "username": "u", "protocol": "sftp"
                }))
                .unwrap()
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        export_lftp(&servers, &HashMap::new(), &path).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(
            body.contains("\nmy_lab sftp://u@a.example.com:22\n"),
            "{body}"
        );
        assert!(
            body.contains("\nmy_lab-2 sftp://u@b.example.com:22\n"),
            "{body}"
        );
    }

    /// A line break in the host added bookmarks of its own
    /// to the file, and a space ended the URL early. Each such profile is
    /// refused by name and field; a non-ASCII name and user still go out.
    #[test]
    fn a_profile_whose_host_or_name_breaks_its_line_is_refused() {
        let payload = "evil sftp://attacker.example.com";
        let profile = |name: &str, host: &str, user: &str| -> LftpExportServer {
            serde_json::from_value(serde_json::json!({
                "id": format!("id-{name}"), "name": name, "host": host,
                "port": 22, "username": user, "protocol": "sftp"
            }))
            .unwrap()
        };
        for brk in crate::bridge_shared::LINE_BREAKS {
            let servers = vec![
                profile(&format!("name{brk}{payload}"), "h.example.com", "u"),
                profile("host", &format!("h.example.com{brk}{payload}"), "u"),
                profile("Büro nas", "nas.example.com", "élodie"),
            ];
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bookmarks");
            let outcome = export_lftp(&servers, &HashMap::new(), &path).unwrap();
            assert_eq!(outcome.exported, 1, "{brk:?}: {:?}", outcome.skipped);
            assert_eq!(outcome.skipped.len(), 2, "{:?}", outcome.skipped);
            for (skip, (server, field)) in outcome
                .skipped
                .iter()
                .zip(servers.iter().zip(["name", "host"]))
            {
                assert_eq!(
                    skip.name,
                    crate::bridge_shared::sanitize_warning_name(&server.name, "export profile")
                );
                assert!(
                    skip.reason.starts_with(&format!("its {field} ")),
                    "{}",
                    skip.reason
                );
                assert!(!skip.reason.contains(payload));
            }
            let body = std::fs::read_to_string(&path).unwrap();
            crate::bridge_shared::assert_no_injected_line(&body, payload);
            assert!(
                body.contains("\nBüro_nas sftp://%C3%A9lodie@nas.example.com:22\n"),
                "{body}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        let outcome = export_lftp(
            &[profile("spaced", "h.example.com x", "u")],
            &HashMap::new(),
            &path,
        )
        .unwrap();
        assert!(
            outcome.skipped[0]
                .reason
                .starts_with("its host holds a space"),
            "{:?}",
            outcome.skipped
        );
    }

    /// lftp's `ParsedURL` splits the user at the last `@` before the first
    /// `/` and the port at a `:`: a raw host `good.example@evil.example`
    /// made lftp open `evil.example` as the user `good.example`. A host with
    /// any character that ends lftp's host is refused; an IPv6 address goes
    /// in brackets (a zone's `%` as `%25`, which lftp decodes), and the
    /// importer, which reads a bookmark as lftp does, gets each one back.
    #[test]
    fn a_bookmark_names_the_server_the_profile_names() {
        let export = |host: &str, port: u32| {
            let server: LftpExportServer = serde_json::from_value(serde_json::json!({
                "id": "id-s", "name": "s", "host": host,
                "port": port, "username": "u", "protocol": "sftp"
            }))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bookmarks");
            let outcome = export_lftp(&[server], &HashMap::new(), &path).unwrap();
            (outcome, std::fs::read_to_string(&path).unwrap_or_default())
        };
        // A WebDAV endpoint is a parsed URL, which keeps `;` and `!` in its
        // host and its path: the host is refused, the path is written encoded.
        let dav = |host: &str| {
            let server: LftpExportServer = serde_json::from_value(serde_json::json!({
                "id": "id-d", "name": "d", "host": host,
                "port": 0, "username": "u", "protocol": "webdav"
            }))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bookmarks");
            let outcome = export_lftp(&[server], &HashMap::new(), &path).unwrap();
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            let back = import_lftp(&path).ok();
            (outcome, body, back)
        };
        for host in ["https://h.example;!id/dav", "https://h.example&evil/dav"] {
            let (outcome, body, _) = dav(host);
            assert_eq!(outcome.exported, 0, "{host}: {body}");
            assert!(
                outcome.skipped[0].reason.starts_with("its host holds"),
                "{host}: {:?}",
                outcome.skipped
            );
        }
        // A path holding what lftp reads as command syntax is not exported:
        // raw it could run a command, encoded it could name another
        // collection (`/dav;v=2` and `/dav%3Bv%3D2` can route apart).
        for host in [
            "https://dav.example.com/dav;!id",
            "https://dav.example.com/dav;v=2",
            "https://dav.example.com:8443/a&b|c'd$(e)/f%20g",
        ] {
            let (outcome, body, _) = dav(host);
            assert_eq!(outcome.exported, 0, "{host}: {body}");
            assert!(
                outcome.skipped[0]
                    .reason
                    .starts_with("its WebDAV endpoint path holds"),
                "{host}: {:?}",
                outcome.skipped
            );
        }
        // Other characters of a path stay as the URL has them, so the
        // server gets the same path, and the importer reads the same folder.
        for (host, written, folder) in [
            (
                "https://dav.example.com/remote.php/dav/files/u@example.com",
                "d https://u@dav.example.com/remote.php/dav/files/u@example.com/\n",
                "/remote.php/dav/files/u@example.com/",
            ),
            (
                "https://dav.example.com:8443/a=b,c+d:e/f%20g",
                "d https://u@dav.example.com:8443/a=b,c+d:e/f%20g/\n",
                "/a=b,c+d:e/f g/",
            ),
        ] {
            let (outcome, body, back) = dav(host);
            assert_eq!(outcome.exported, 1, "{host}: {:?}", outcome.skipped);
            assert!(body.ends_with(written), "{host}: {body}");
            let back = back.expect("should reimport");
            assert_eq!(
                back.servers[0].initial_path.as_deref(),
                Some(folder),
                "{body}"
            );
        }
        let (outcome, _) = export("", 22);
        assert!(
            outcome.skipped[0].reason.starts_with("its host is empty"),
            "{:?}",
            outcome.skipped
        );
        // What lftp, and the importer, read from the host written raw.
        let raw = parse_bookmark_url("sftp://u@good.example@evil.example/srv").unwrap();
        assert_eq!(raw.host, "evil.example");
        for host in [
            "good.example@evil.example",
            "evil.example/x",
            "h.example:2222",
            "h.example?x",
            "h.example#x",
            "[evil]h",
            "h%2eexample",
            "h\\evil.example",
            "h.example;!id>p",
            "h.example&evil",
            "h.example|evil",
            "h.example$(evil)",
            "h.example`evil`",
            "h.example'evil",
            "h.example\"evil",
            "h.example>evil",
            "-oevil.example",
        ] {
            let (outcome, body) = export(host, 22);
            assert_eq!(outcome.exported, 0, "{host}: {body}");
            assert!(
                outcome.skipped[0].reason.starts_with("its host holds"),
                "{host}: {:?}",
                outcome.skipped
            );
            assert!(!body.contains("evil"), "{body}");
        }
        for (host, port, written, read_host) in [
            ("::1", 2222, "sftp://u@[::1]:2222\n", "[::1]"),
            (
                "[2001:db8::1]",
                22,
                "sftp://u@[2001:db8::1]:22\n",
                "[2001:db8::1]",
            ),
            (
                "fe80::1%eth0",
                22,
                "sftp://u@[fe80::1%25eth0]:22\n",
                "[fe80::1%eth0]",
            ),
            (
                "nas.example.com",
                2222,
                "sftp://u@nas.example.com:2222\n",
                "nas.example.com",
            ),
        ] {
            let (outcome, body) = export(host, port);
            assert_eq!(outcome.exported, 1, "{host}: {:?}", outcome.skipped);
            assert!(body.ends_with(&format!("s {written}")), "{body}");
            let back = parse_bookmark_url(written.trim_end()).unwrap();
            assert_eq!(
                (back.host.as_str(), back.port),
                (read_host, port),
                "{written}"
            );
        }
        // Unbracketed, two or more `:` make the whole authority lftp's host,
        // and lftp percent-decodes it.
        for (url, host, port) in [
            ("sftp://u@::1/srv", "[::1]", 22),
            ("sftp://u@::1:/srv", "[::1]", 22),
            ("sftp://u@[::1]:2222:/srv", "[::1]", 2222),
            ("sftp://u@nas.example.com:/srv", "nas.example.com", 22),
        ] {
            let back = parse_bookmark_url(url).unwrap();
            assert_eq!((back.host.as_str(), back.port), (host, port), "{url}");
        }
        let (outcome, body) = export("b\u{fc}ro_1.example", 22);
        assert_eq!(outcome.exported, 1, "{:?}", outcome.skipped);
        assert!(body.contains("sftp://u@b\u{fc}ro_1.example"), "{body}");
        // A cleartext WebDAV bookmark keeps its scheme in the host, as a URL
        // the connection can open: an IPv6 address in brackets, the port
        // only off 80.
        for (url, host) in [
            ("http://u@2001:db8::1/dav", "http://[2001:db8::1]"),
            (
                "http://u@[2001:db8::1]:8080/dav",
                "http://[2001:db8::1]:8080",
            ),
            ("http://u@dav.example.com/dav", "http://dav.example.com"),
            (
                "http://u@dav.example.com:8080/dav",
                "http://dav.example.com:8080",
            ),
            // Decoded, `%3A%3A1` is `::1`: bracketed like the written form.
            ("http://u@%3A%3A1:8080/dav", "http://[::1]:8080"),
            ("http://u@[%3A%3A1]:8080/dav", "http://[::1]:8080"),
        ] {
            let back = parse_bookmark_url(url).unwrap();
            assert_eq!(back.host, host, "{url}");
        }
        // A port that is not a port number makes no profile: read as the
        // default port it would open another service of the host.
        for url in [
            "sftp://u@[%3A%3A1]:2222:2223/srv",
            "sftp://u@h.example:22x/srv",
            "sftp://u@h.example:0/srv",
            "sftp://u@h.example:70000/srv",
            // FTP and WebDAV ports are digits; ssh reads `+22` for SFTP.
            "ftp://u@h.example:+21/srv",
            "https://u@h.example:+443/dav",
        ] {
            assert_eq!(
                parse_bookmark_url(url).err().as_deref(),
                Some(BAD_BOOKMARK_PORT),
                "{url}"
            );
        }
        // Text after the bracket that is no `:port` belongs to the host,
        // which the host check refuses.
        let reason = parse_bookmark_url("sftp://u@[::1]x/srv")
            .err()
            .unwrap_or_default();
        assert!(reason.starts_with("bookmark host refused"), "{reason}");
        let back6 = parse_bookmark_url("sftp://u@[%3A%3A1]:2222/srv").unwrap();
        assert_eq!((back6.host.as_str(), back6.port), ("[::1]", 2222));
        let back = parse_bookmark_url("sftp://u@nas%2Eexample.com:2222/srv").unwrap();
        // A host that, decoded, is not a host name makes no profile: the
        // WebDAV connection would read it as a user on another server.
        for url in [
            "https://u:pw@good.example%40evil.example/dav",
            "sftp://u@good.example%40evil.example/srv",
            "ftp://u@evil.example%2Fx/",
            "sftp://u@h.example%3A2222/srv",
            "sftp://u@[evil]h/srv",
            "sftp://u@[not-ipv6]/srv",
            "sftp://u@[%20::1]/srv",
            "sftp://u@h.example;!id>p/srv",
            "sftp://u@h.example%3B!id/srv",
        ] {
            let reason = parse_bookmark_url(url).err().unwrap_or_default();
            assert!(reason.starts_with("bookmark host "), "{url}: {reason}");
            assert!(!reason.contains("export again"), "{url}: {reason}");
        }
        // The import shows why: what lftp would do with the host, and not
        // the host, which may hold a credential written in the wrong field.
        assert_eq!(
            parse_bookmark_url("sftp://u@h.example;!id/srv").err().as_deref(),
            Some(
                "bookmark host refused: its host holds ';', which lftp reads as command syntax when it opens the bookmark, so the bookmark could run a command"
            )
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        std::fs::write(
            &path,
            "leak sftp://u@deploy%3Asynthsecret77%40nas.example/srv\n",
        )
        .unwrap();
        let result = import_lftp(&path).unwrap();
        let report = serde_json::to_string(&result.skipped).unwrap();
        assert!(report.contains("bookmark host refused"), "{report}");
        assert!(!report.contains("synthsecret77"), "{report}");
        assert_eq!((back.host.as_str(), back.port), ("nas.example.com", 2222));
    }

    /// lftp opens an SFTP or FISH bookmark through `ssh`, with `-l` and `-p`
    /// only for a user and a port the URL names: the server is the one ssh
    /// reads from the account's ssh config.
    #[test]
    fn an_sftp_bookmark_opens_the_server_ssh_connects_to() {
        let config = "Host nas\n  HostName 10.0.0.5\n  Port 2222\n  User backup\n  IdentityFile /k/id_nas\n\nHost hop\n  HostName inner.example\n  ProxyJump bastion.example\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        std::fs::write(
            &path,
            "a sftp://nas/srv\nb sftp://u@nas/srv\nc sftp://u@nas:22/srv\nd fish://nas/srv\ne sftp://u@hop/srv\nf ftp://nas/srv\ng sftp://u@other.example/srv\n",
        )
        .unwrap();
        let result =
            crate::ssh_config_import::test_ssh_config::with(config, || import_lftp(&path).unwrap());
        let got = |name: &str| {
            let s = result.servers.iter().find(|s| s.name == name).unwrap();
            (s.host.as_str(), s.port, s.username.as_str())
        };
        assert_eq!(got("a"), ("10.0.0.5", 2222, "backup"));
        assert_eq!(got("b"), ("10.0.0.5", 2222, "u"));
        assert_eq!(got("c"), ("10.0.0.5", 22, "u"));
        assert_eq!(got("d"), ("10.0.0.5", 2222, "backup"));
        // FTP does not go through ssh.
        assert_eq!(got("f"), ("nas", 21, ""));
        assert_eq!(got("g"), ("other.example", 22, "u"));
        let key = result.servers.iter().find(|s| s.name == "a").unwrap();
        assert_eq!(
            key.options.as_ref().unwrap()["private_key_path"],
            "/k/id_nas"
        );
        let hop = result.skipped.iter().find(|s| s.name == "e").unwrap();
        assert!(
            hop.reason.starts_with("lftp opens it through ssh") && hop.reason.contains("jump host"),
            "{}",
            hop.reason
        );
        // With no ssh config: the host as written, port 22.
        let result = import_lftp(&path).unwrap();
        let s = result.servers.iter().find(|s| s.name == "a").unwrap();
        assert_eq!((s.host.as_str(), s.port), ("nas", 22));
        assert!(s.options.is_none());
    }

    /// A profile with a key signs in with the key only, where ssh falls back
    /// to the password: a bookmark that carries a password gets no key from
    /// the ssh config, so a key the server refuses cannot hide the password
    /// that works. The host, port and user still come from the config.
    #[test]
    fn an_sftp_bookmark_with_a_password_keeps_password_login() {
        let config = "Host nas\n  HostName 10.0.0.5\n  Port 2222\n  IdentityFile /k/id_nas\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        std::fs::write(&path, "pw sftp://u:synthpw@nas/srv\nkey sftp://u@nas/srv\n").unwrap();
        let result =
            crate::ssh_config_import::test_ssh_config::with(config, || import_lftp(&path).unwrap());
        let get = |name: &str| result.servers.iter().find(|s| s.name == name).unwrap();
        let pw = get("pw");
        assert_eq!(
            (pw.host.as_str(), pw.port, pw.username.as_str()),
            ("10.0.0.5", 2222, "u")
        );
        assert!(pw.credential.is_some());
        assert!(pw.options.is_none(), "{:?}", pw.options);
        let key = get("key");
        assert!(key.credential.is_none());
        assert_eq!(
            key.options.as_ref().unwrap()["private_key_path"],
            "/k/id_nas"
        );
    }

    /// An SFTP port, 22 too, is written: without it lftp gives ssh no `-p`
    /// and ssh's config picks the port. A profile with no port names none.
    #[test]
    fn an_sftp_bookmark_names_the_port_the_profile_names() {
        let servers: Vec<LftpExportServer> = [("a", 22), ("b", 0), ("c", 2222)]
            .iter()
            .map(|(name, port)| {
                serde_json::from_value(serde_json::json!({
                    "id": name, "name": name, "host": "nas.example.com",
                    "port": port, "username": "u", "protocol": "sftp"
                }))
                .unwrap()
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        export_lftp(&servers, &HashMap::new(), &path).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("\na sftp://u@nas.example.com:22\n"), "{body}");
        assert!(body.contains("\nb sftp://u@nas.example.com\n"), "{body}");
        assert!(
            body.contains("\nc sftp://u@nas.example.com:2222\n"),
            "{body}"
        );
    }

    /// lftp's sftp runs ssh, which reads the account's ssh config; AeroFTP
    /// connects to the profile's host and port without it. A bookmark ssh
    /// would open on another server is not written, and the config is read
    /// once for the export, and not for one with no SFTP profile.
    #[test]
    fn an_sftp_bookmark_ssh_sends_elsewhere_is_not_exported() {
        let loads = || crate::ssh_config_import::test_ssh_config::LOADS.with(|n| n.get());
        let config = "Host nas.example\n  HostName other.example\n\nHost moved\n  Port 2222\n";
        let servers: Vec<LftpExportServer> = [
            ("a", "nas.example", 22, "sftp"),
            ("b", "moved", 0, "sftp"),
            ("c", "moved", 2222, "sftp"),
            ("d", "plain.example", 22, "sftp"),
            ("e", "nas.example", 21, "ftp"),
        ]
        .iter()
        .map(|(name, host, port, protocol)| {
            serde_json::from_value(serde_json::json!({
                "id": name, "name": name, "host": host,
                "port": port, "username": "u", "protocol": protocol
            }))
            .unwrap()
        })
        .collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        let before = loads();
        let outcome = crate::ssh_config_import::test_ssh_config::with(config, || {
            export_lftp(&servers, &HashMap::new(), &path).unwrap()
        });
        assert_eq!(loads() - before, 1);
        let body = std::fs::read_to_string(&path).unwrap();
        for (name, to) in [
            ("a", "to other.example on port 22"),
            ("b", "to moved on port 2222"),
        ] {
            let skip = outcome.skipped.iter().find(|s| s.name == name).unwrap();
            assert!(
                skip.reason.contains(to) && skip.reason.contains("would open another server"),
                "{}",
                skip.reason
            );
            assert!(!body.contains(&format!("\n{name} ")), "{body}");
        }
        assert!(body.contains("\nc sftp://u@moved:2222\n"), "{body}");
        assert!(body.contains("\nd sftp://u@plain.example:22\n"), "{body}");
        assert!(body.contains("\ne ftp://u@nas.example\n"), "{body}");
        let before = loads();
        export_lftp(&servers[4..], &HashMap::new(), &path).unwrap();
        assert_eq!(loads(), before);
    }

    /// lftp gives ssh an SFTP port as written, and ssh reads `+2222` and a
    /// service name; FTP keeps digits. A port past 65535 is not exported.
    #[test]
    fn an_sftp_bookmark_port_is_read_as_ssh_reads_it() {
        assert_eq!(
            parse_bookmark_url("sftp://u@nas/srv").map(|m| m.port_named),
            Ok(false)
        );
        let m = parse_bookmark_url("sftp://u@nas:+2222/srv").unwrap();
        assert_eq!((m.port, m.port_named), (2222, true));
        assert_eq!(
            parse_bookmark_url("fish://u@nas:02222/srv").map(|m| m.port),
            Ok(2222)
        );
        for url in [
            "ftp://u@nas:+21/srv",
            "sftp://u@nas:0/srv",
            "sftp://u@nas:65536/srv",
        ] {
            assert_eq!(
                parse_bookmark_url(url).err().as_deref(),
                Some(BAD_BOOKMARK_PORT),
                "{url}"
            );
        }
        let servers: Vec<LftpExportServer> = vec![serde_json::from_value(serde_json::json!({
            "id": "a", "name": "a", "host": "nas.example.com",
            "port": 65536, "username": "u", "protocol": "sftp"
        }))
        .unwrap()];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        let outcome = export_lftp(&servers, &HashMap::new(), &path).unwrap();
        assert_eq!(outcome.exported, 0);
        assert!(outcome.skipped[0]
            .reason
            .starts_with("its port is past 65535"));
    }

    /// The ssh configs are read once for an import, at its first SFTP or
    /// FISH bookmark, and not at all for one without.
    #[test]
    fn an_import_reads_the_ssh_configs_once() {
        let loads = || crate::ssh_config_import::test_ssh_config::LOADS.with(|n| n.get());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        std::fs::write(
            &path,
            "a ftp://nas/srv\nb sftp://u@nas/srv\nc fish://u@nas/srv\nd sftp://u@lab/srv\n",
        )
        .unwrap();
        let before = loads();
        assert_eq!(import_lftp(&path).unwrap().servers.len(), 4);
        assert_eq!(loads() - before, 1);
        std::fs::write(&path, "a ftp://nas/srv\nb https://dav.example.com/dav\n").unwrap();
        let before = loads();
        import_lftp(&path).unwrap();
        assert_eq!(loads(), before);
    }
}
