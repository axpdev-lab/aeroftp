// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Import server profiles from WinSCP configuration files.
//!
//! Parses `WinSCP.ini` or exported session files (INI format), maps WinSCP
//! `FSProtocol` + `Ftps` fields to AeroFTP ProviderType, and de-obfuscates
//! WinSCP passwords (XOR-based with well-known algorithm: NOT real encryption).
//!
//! Imported credentials are stored in our AES-256-GCM vault, upgrading security
//! from WinSCP's reversible obfuscation to proper authenticated encryption.

use crate::profile_export::ServerProfileExport;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// ============ WinSCP password de-obfuscation ============
// Source: WinSCP source code (Security.cpp / ScpPassword)
// This is NOT encryption: the algorithm is public and fully reversible.

const PWALG_SIMPLE_MAGIC: u8 = 0xA3;
const PWALG_SIMPLE_FLAG: u8 = 0xFF;

/// Parse a single hex character to its numeric value (0-15).
fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'F' => Some(c - b'A' + 10),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// Decode the next byte from a WinSCP hex-nibble stream.
/// Consumes 2 characters from the iterator.
fn dec_next_char(nibbles: &mut impl Iterator<Item = u8>) -> Option<u8> {
    let a = nibbles.next()?;
    let b = nibbles.next()?;
    Some((!((a << 4) | b)) ^ PWALG_SIMPLE_MAGIC)
}

/// De-obfuscate a WinSCP password.
///
/// The `key` parameter is `username + hostname` (concatenated).
/// If `PasswordPlain` is available, use that directly instead.
pub fn decode_winscp_password(hex_str: &str, key: &str) -> Result<String, String> {
    if hex_str.is_empty() {
        return Ok(String::new());
    }

    // Parse hex string into nibble values
    let nibble_values: Vec<u8> = hex_str
        .bytes()
        .map(|b| hex_nibble(b).ok_or_else(|| format!("invalid hex char: {}", b as char)))
        .collect::<Result<Vec<_>, _>>()?;

    let mut nibbles = nibble_values.into_iter();

    // Read flag byte
    let flag = dec_next_char(&mut nibbles).ok_or("password too short: missing flag")?;

    let length: usize;

    if flag == PWALG_SIMPLE_FLAG {
        // Extended format: version byte + length
        let version = dec_next_char(&mut nibbles).ok_or("password too short: missing version")?;
        if version == 0x02 {
            // 16-bit length (big-endian)
            let hi = dec_next_char(&mut nibbles).ok_or("password too short: missing length hi")?;
            let lo = dec_next_char(&mut nibbles).ok_or("password too short: missing length lo")?;
            length = ((hi as usize) << 8) | (lo as usize);
        } else {
            // 8-bit length
            length =
                dec_next_char(&mut nibbles).ok_or("password too short: missing length")? as usize;
        }
    } else {
        length = flag as usize;
    }

    // Read and skip random padding
    let shift = dec_next_char(&mut nibbles).ok_or("password too short: missing shift")? as usize;
    for _ in 0..shift {
        // Skip `shift` decoded chars (each consumes 2 nibbles)
        if dec_next_char(&mut nibbles).is_none() {
            break;
        }
    }

    // Read the actual data
    let mut result = Vec::with_capacity(length);
    for _ in 0..length {
        match dec_next_char(&mut nibbles) {
            Some(ch) => result.push(ch),
            None => break,
        }
    }

    let decoded = String::from_utf8(result)
        .map_err(|_| "password contains invalid UTF-8 after de-obfuscation".to_string())?;

    // In extended format, the key (username+host) is prepended to the plaintext:
    // strip it. Both `key` and `decoded` come straight from the imported file, so
    // `key.len()` is NOT a guaranteed UTF-8 char boundary of `decoded`; a raw
    // byte-slice `decoded[key.len()..]` panics on a crafted WinSCP.ini whose
    // de-obfuscated password lands a multi-byte char across that index. Use a
    // boundary-safe slice and fall back to the raw decoded string when the prefix
    // does not line up (shorter than the key, or a mid-char boundary).
    // CLAUDE-AV-B9-01
    if flag == PWALG_SIMPLE_FLAG {
        match decoded.get(key.len()..) {
            Some(stripped) => Ok(stripped.to_string()),
            None => Ok(decoded),
        }
    } else {
        Ok(decoded)
    }
}

// ============ Session names ============
//
// WinSCP keeps a session under `[Sessions\<name>]`, where `<name>` is its
// `MungeStr` of the session name (`source/core/HierarchicalStorage.cpp` in
// WinSCP's source; `OpenSubKey` -> `MungeKeyName` -> `MungeStr` with
// `ForceAnsi` off), and reads it back with `UnMungeStr`.

/// The UTF-8 BOM WinSCP puts in front of a non-ASCII session name, so
/// `UnMungeStr` reads what follows as UTF-8 and not in the ANSI code page.
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// Decode a WinSCP session name, as WinSCP's `UnMungeStr` does: each `%XX`
/// back to its byte, then, when the bytes start with the UTF-8 BOM, the
/// UTF-8 text after it (`%EF%BB%BFCaf%C3%A9` -> `Café`). Bytes without the
/// BOM are what WinSCP reads in the ANSI code page of the machine that wrote
/// them, which a file import cannot know: they are read as UTF-8 when they
/// are UTF-8 (ASCII always is) and lossily otherwise. A `%` not followed by
/// two hex digits is kept as written.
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
    let text = decoded_bytes
        .strip_prefix(UTF8_BOM)
        .unwrap_or(&decoded_bytes);
    String::from_utf8_lossy(text).into_owned()
}

/// A profile name as the WinSCP session name WinSCP itself writes for it:
/// WinSCP's `MungeStr` with `ForceAnsi` off. A name with a non-ASCII
/// character is its UTF-8 bytes after the UTF-8 BOM (`ToUnicode` adds the BOM
/// when the UTF-8 form is longer than the UTF-16 one, which is exactly when a
/// character is not ASCII), an ASCII name its own bytes. Those bytes then go
/// through PuTTY's `escape_registry_key`, which WinSCP calls: `%XX` for a
/// space, `\`, `*`, `?`, `%`, a byte below space or above `~` (the BOM
/// included) and a `.` in first position. `/` is kept, and WinSCP reads it as
/// a folder separator.
fn winscp_session_name(name: &str) -> String {
    let mut bytes = Vec::with_capacity(UTF8_BOM.len() + name.len());
    if !name.is_ascii() {
        bytes.extend_from_slice(UTF8_BOM);
    }
    bytes.extend_from_slice(name.as_bytes());

    let mut out = String::with_capacity(bytes.len());
    for (idx, &b) in bytes.iter().enumerate() {
        let escape = matches!(b, b' ' | b'\\' | b'*' | b'?' | b'%')
            || !(b' '..=b'~').contains(&b)
            || (idx == 0 && b == b'.');
        if escape {
            out.push_str(&format!("%{:02X}", b));
        } else {
            // What is left is printable ASCII: one byte is one char.
            out.push(char::from(b));
        }
    }
    out
}

// ============ INI Parser ============

/// A parsed WinSCP session: key/value pairs.
type WinScpSession = HashMap<String, String>;

/// Parse WinSCP.ini format, returning only `[Sessions\*]` sections.
fn parse_winscp_ini(content: &str) -> HashMap<String, WinScpSession> {
    let mut sessions: HashMap<String, WinScpSession> = HashMap::new();
    let mut current_section: Option<String> = None;

    for line in content.lines() {
        let line = line.trim();

        if line.is_empty() || line.starts_with(';') {
            continue;
        }

        // Section header: [Sessions\name]
        if line.starts_with('[') && line.ends_with(']') {
            let section = &line[1..line.len() - 1];
            if let Some(name) = section.strip_prefix("Sessions\\") {
                // Skip Default Settings
                let decoded = url_decode(name);
                if decoded != "Default Settings" && sessions.len() < MAX_SESSIONS {
                    sessions.entry(decoded.clone()).or_default();
                    current_section = Some(decoded);
                } else {
                    current_section = None;
                }
            } else {
                current_section = None;
            }
            continue;
        }

        // Key=Value (WinSCP uses = without spaces typically)
        if let Some(ref section) = current_section {
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim().to_string();
                let value = value.trim().to_string();
                if let Some(sec) = sessions.get_mut(section) {
                    sec.insert(key, value);
                }
            }
        }
    }

    sessions
}

// ============ Protocol Mapping ============

struct MappedProfile {
    protocol: String,
    host: String,
    port: u32,
    username: String,
    password: Option<String>,
    options: Option<serde_json::Value>,
    initial_path: Option<String>,
}

/// Map a WinSCP session to an AeroFTP profile.
///
/// Protocol determination: `FSProtocol` + `Ftps` fields combined.
fn map_session(name: &str, fields: &WinScpSession) -> Option<MappedProfile> {
    let raw_host = fields.get("HostName").filter(|h| !h.is_empty())?;
    let bare_account = raw_host.rsplit_once('@').filter(|(account, _)| {
        !raw_host.contains("://")
            && !account.contains(':')
            && !account.is_empty()
            && !raw_host.contains(['/', '?', '#'])
    });
    let host_field = bare_account.map_or(raw_host.as_str(), |(_, host)| host);
    let clean_host = crate::bridge_shared::try_hostname_field(host_field)?;
    let (host, inline_port) = crate::bridge_shared::split_host_port(&clean_host)?;
    let fs_protocol: u32 = fields
        .get("FSProtocol")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1); // default: SFTP
    let ftps: u32 = fields.get("Ftps").and_then(|v| v.parse().ok()).unwrap_or(0);
    let port: u32 = fields
        .get("PortNumber")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0); // 0 means "use default"
    let username = bare_account
        .map(|(account, _)| account.to_string())
        .unwrap_or_else(|| fields.get("UserName").cloned().unwrap_or_default());

    // Decode password
    let password = if let Some(plain) = fields.get("PasswordPlain") {
        if !plain.is_empty() {
            Some(plain.clone())
        } else {
            None
        }
    } else if let Some(hex) = fields.get("Password") {
        if !hex.is_empty() {
            let key = if bare_account.is_some() {
                format!("{username}{host_field}")
            } else {
                format!("{username}{raw_host}")
            };
            match decode_winscp_password(hex, &key) {
                Ok(pw) if !pw.is_empty() => Some(pw),
                Ok(_) => None,
                Err(e) => {
                    log::warn!(
                        "WinSCP password decode failed for '{}': {}",
                        crate::bridge_shared::sanitize_warning_name(name, "WinSCP session"),
                        e
                    );
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let remote_dir = fields
        .get("RemoteDirectory")
        .filter(|d| !d.is_empty())
        .cloned();

    let (protocol, default_port) = match (fs_protocol, ftps) {
        // WinSCP's 0 is SCP only, 1 SFTP with SCP fallback (its default)
        // and 2 SFTP only: SCP, and SFTP with the fallback on or off.
        (0, _) => ("scp", 22u32),
        (1, _) | (2, _) => ("sftp", 22),
        // FTP
        (5, 0) => ("ftp", 21),
        // FTPS implicit (port 990)
        (5, 1) => ("ftps", 990),
        // FTPS explicit SSL/TLS
        (5, 2) | (5, 3) => ("ftps", 21),
        // WebDAV
        (6, 0) => ("webdav", 80),
        (6, 1) => ("webdav", 443),
        // S3
        (7, _) => ("s3", 443),
        // Unknown protocol: skip
        _ => {
            log::info!(
                "WinSCP session '{}': unsupported FSProtocol={} Ftps={}",
                crate::bridge_shared::sanitize_warning_name(name, "WinSCP session"),
                fs_protocol,
                ftps
            );
            return None;
        }
    };

    let actual_port = if port == 0 {
        inline_port.map(u32::from).unwrap_or(default_port)
    } else {
        port
    };

    // Build protocol-specific options
    let mut options = serde_json::Map::new();

    match protocol {
        // Ftps=1 means HTTPS for WebDAV, 0 plain HTTP. Stored as
        // `webdavScheme`, the key the connection reads: the `useSsl` written
        // before was read by nothing but this file's own export, so an HTTPS
        // site on another port than 443 connected as the host's auto default.
        // The bridge import (`finish_bridge_import` and `importedServerProfile`)
        // resets `http` to `https` before returning/saving the profile unless
        // the user explicitly keeps it in the security review.
        "webdav" => {
            let scheme = if ftps == 1 { "https" } else { "http" };
            options.insert(
                "webdavScheme".to_string(),
                serde_json::Value::String(scheme.to_string()),
            );
        }
        "ftps" => {
            // Implicit vs explicit, under `tlsMode`: the key the GUI stores
            // and the connection reads (an `ftpsMode` was read by nothing, so
            // an explicit site on port 21 connected as implicit FTPS).
            if ftps == 1 {
                options.insert(
                    "tlsMode".to_string(),
                    serde_json::Value::String("implicit".to_string()),
                );
            } else {
                options.insert(
                    "tlsMode".to_string(),
                    serde_json::Value::String("explicit".to_string()),
                );
            }
        }
        "sftp" if fs_protocol == 2 => {
            options.insert(
                "allowScpFallback".to_string(),
                serde_json::Value::Bool(false),
            );
        }
        "s3" => {
            if let Some(region) = fields.get("S3DefaultRegion").filter(|r| !r.is_empty()) {
                options.insert(
                    "region".to_string(),
                    serde_json::Value::String(region.clone()),
                );
            }
            let url_style = fields
                .get("S3UrlStyle")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            if url_style == 1 {
                options.insert("forcePathStyle".to_string(), serde_json::Value::Bool(true));
            }
        }
        _ => {}
    }

    let options_val = if options.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(options))
    };

    Some(MappedProfile {
        protocol: protocol.to_string(),
        host: host.clone(),
        port: actual_port,
        username,
        password,
        options: options_val,
        initial_path: remote_dir,
    })
}

// ============ Default config path detection ============

/// Returns the default WinSCP.ini path for the current platform.
///
/// WinSCP is Windows-only, but users might export sessions as .ini files
/// and import them on any platform.
pub fn default_winscp_config_path() -> Option<PathBuf> {
    // Primary: %APPDATA%\WinSCP\WinSCP.ini
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let path = PathBuf::from(appdata).join("WinSCP").join("WinSCP.ini");
            if path.exists() {
                return Some(path);
            }
        }
        // Portable: WinSCP.ini next to WinSCP.exe (common in portable installs)
        // We can't reliably detect this without user input
    }

    // On non-Windows, there's no default location: user must browse
    None
}

// ============ Public API ============

/// Result of importing WinSCP config.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WinScpImportResult {
    pub servers: Vec<ServerProfileExport>,
    pub skipped: Vec<WinScpSkippedSession>,
    pub warnings: Vec<WinScpImportWarning>,
    pub source_path: String,
    pub total_sessions: usize,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WinScpImportWarning {
    pub name: String,
    pub reason: String,
}

/// A session that was skipped (unsupported protocol).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WinScpSkippedSession {
    pub name: String,
    pub fs_protocol: String,
    pub reason: String,
}

/// Decode a WinSCP INI boolean (`winscp/winscp`
/// `source/core/HierarchicalStorage.cpp:174, 1441-1479`): `BoolMapping` maps
/// case-insensitive `"on"`/`"off"` before falling back to integer parsing
/// (`!= 0` is `true`, `0` is `false`).
fn parse_winscp_bool(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("on") {
        return Some(true);
    }
    if trimmed.eq_ignore_ascii_case("off") {
        return Some(false);
    }
    trimmed.parse::<i64>().ok().map(|v| v != 0)
}

/// Decode a WinSCP `ProxyMethod` INI value (`winscp/winscp`
/// `source/core/SessionData.cpp:24-25, 849` and
/// `HierarchicalStorage.cpp:1455-1479`): accepts case-insensitive enum names
/// (`None;SOCKS4;SOCKS5;HTTP;Telnet;Cmd` -> `0..=5`) as well as numeric values.
fn parse_winscp_proxy_method(raw: &str) -> u32 {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "none" => 0,
        "socks4" => 1,
        "socks5" => 2,
        "http" => 3,
        "telnet" => 4,
        "cmd" => 5,
        _ => trimmed.parse::<u32>().unwrap_or(0),
    }
}

/// Whether `host` resolves to the local loopback interface (`localhost`,
/// `*.localhost`, `127.0.0.0/8`, `::1`, or an IPv4-mapped form). When `Tunnel=1` is set in WinSCP,
/// loopback addresses are relative to the bastion host rather than the local
/// machine, so importing them as a direct profile would target the wrong host.
fn is_loopback_target(host: &str) -> bool {
    let trimmed = host.trim();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let lower = bare.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    bare.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback(),
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or_else(|| v6.is_loopback(), |v4| v4.is_loopback()),
    })
}

/// Maximum number of sessions to parse (defense against DoS with crafted files).
const MAX_SESSIONS: usize = 10_000;

/// Import all supported sessions from a WinSCP.ini or exported sessions file.
pub fn import_winscp(config_path: &Path) -> Result<WinScpImportResult, String> {
    let content = crate::bridge_shared::read_bounded_utf8_file(
        config_path,
        crate::bridge_shared::MAX_IMPORT_FILE_BYTES,
    )
    .map_err(|e| format!("Read WinSCP config: {}", e))?;

    let sessions = parse_winscp_ini(&content);
    let total_sessions = sessions.len();
    let mut servers = Vec::new();
    let mut skipped = Vec::new();
    let mut warnings = Vec::new();

    for (name, fields) in &sessions {
        let fs_protocol_str = fields.get("FSProtocol").cloned().unwrap_or_default();
        let safe_fs_protocol = if fs_protocol_str.bytes().all(|b| b.is_ascii_digit()) {
            fs_protocol_str
        } else {
            "unknown".to_string()
        };

        match map_session(name, fields) {
            Some(mapped) => {
                let warn_name = crate::bridge_shared::sanitize_warning_name(name, "WinSCP session");
                let has_tunnel = fields
                    .get("Tunnel")
                    .and_then(|value| parse_winscp_bool(value))
                    == Some(true);
                if has_tunnel && is_loopback_target(&mapped.host) {
                    skipped.push(WinScpSkippedSession {
                        name: warn_name,
                        fs_protocol: safe_fs_protocol,
                        reason: "WinSCP reaches this loopback host through an SSH tunnel (Tunnel=1), so importing it directly would target the local machine instead of the bastion; configure a reachable destination manually".to_string(),
                    });
                    continue;
                }
                let is_ftp = matches!(mapped.protocol.as_str(), "ftp" | "ftps");
                let is_neon = matches!(mapped.protocol.as_str(), "webdav" | "s3");
                let proxy_method = fields
                    .get("ProxyMethod")
                    .map(|value| parse_winscp_proxy_method(value))
                    .unwrap_or(0);
                // WinSCP defaults `ProxyHost` to `"proxy"`
                // (`winscp/winscp` `source/core/SessionData.cpp:352, 850`);
                // only an explicit empty `ProxyHost=` leaves it empty.
                let has_proxy_host = match fields.get("ProxyHost") {
                    Some(value) => !value.trim().is_empty(),
                    None => true,
                };
                // Effective generic proxy by WinSCP backend:
                // - FTP (`source/core/FtpFileSystem.cpp:2777-2802`): only SOCKS4 (1),
                //   SOCKS5 (2), and HTTP (3); Telnet (4), local command (5), and
                //   SSH TCP/IP (6) map to PROXYTYPE_NOPROXY.
                // - WebDAV/S3 (`source/core/WebDAVFileSystem.cpp:287-293`,
                //   `S3FileSystem.cpp:648-655`, `NeonIntf.cpp:95-108`): SOCKS4 (1) and
                //   SOCKS5 (2) configure `ne_session_socks_proxy`; any other non-zero
                //   method configures an HTTP proxy (`ne_session_proxy`) only when
                //   `ProxyHost` is non-empty.
                // - SFTP/SCP: any non-zero `ProxyMethod` is forwarded to PuTTY.
                let generic_proxy_kind = if is_ftp {
                    match proxy_method {
                        1 => Some("SOCKS4"),
                        2 => Some("SOCKS5"),
                        3 => Some("HTTP"),
                        _ => None,
                    }
                } else if is_neon {
                    match proxy_method {
                        0 => None,
                        1 => Some("SOCKS4"),
                        2 => Some("SOCKS5"),
                        _ if has_proxy_host => Some("HTTP"),
                        _ => None,
                    }
                } else if proxy_method != 0 {
                    // WinSCP `TProxyMethod` (`winscp/winscp` `source/core/SessionData.h:19`):
                    // pmNone, pmSocks4, pmSocks5, pmHTTP, pmTelnet, pmCmd, pmSshTcpIp.
                    Some(match proxy_method {
                        1 => "SOCKS4",
                        2 => "SOCKS5",
                        3 => "HTTP",
                        4 => "Telnet",
                        5 => "local command",
                        6 => "SSH TCP/IP",
                        _ => "unknown",
                    })
                } else {
                    None
                };
                if let Some(kind) = generic_proxy_kind {
                    warnings.push(WinScpImportWarning {
                        name: warn_name.clone(),
                        reason: format!(
                            "WinSCP uses {kind} proxy method {proxy_method} for this session; the proxy is not imported and AeroFTP will connect directly"
                        ),
                    });
                }
                let ftp_proxy_logon_type = fields
                    .get("FtpProxyLogonType")
                    .and_then(|value| value.trim().parse::<u32>().ok())
                    .unwrap_or(0);
                // WinSCP hands both options to its FTP engine independently
                // (`source/core/FtpFileSystem.cpp:2777-2816`: OPTION_PROXYTYPE
                // and OPTION_LOGONTYPE), so a generic proxy does not hide the
                // FTP proxy logon setting.
                if is_ftp && ftp_proxy_logon_type != 0 {
                    warnings.push(WinScpImportWarning {
                        name: warn_name.clone(),
                        reason: format!(
                            "WinSCP uses FTP proxy logon type {ftp_proxy_logon_type} for this session; the proxy is not imported and AeroFTP will connect directly"
                        ),
                    });
                }
                // Connection > Tunnel: WinSCP opens an SSH connection to
                // `TunnelHostName` and reaches `HostName` through it, for
                // every protocol. Omit `TunnelHostName` and tunnel credentials.
                if has_tunnel {
                    warnings.push(WinScpImportWarning {
                        name: warn_name.clone(),
                        reason: "WinSCP reaches this session through an SSH tunnel (Tunnel=1); the tunnel is not imported and AeroFTP will connect directly".to_string(),
                    });
                }
                if matches!(mapped.protocol.as_str(), "ftp" | "ftps")
                    && fields
                        .get("FtpPasvMode")
                        .and_then(|value| parse_winscp_bool(value))
                        == Some(false)
                {
                    warnings.push(WinScpImportWarning {
                        name: warn_name,
                        reason: "WinSCP requires active FTP for this session; AeroFTP supports passive FTP only".to_string(),
                    });
                }
                // Sanitize the complete decoded name before extracting the folder leaf.
                let safe_name = crate::bridge_shared::sanitize_warning_name(name, "WinSCP session");
                let display_name = safe_name
                    .rsplit('/')
                    .next()
                    .unwrap_or(&safe_name)
                    .to_string();
                let id = format!(
                    "winscp-{}-{}",
                    display_name.to_lowercase().replace(' ', "-"),
                    &crate::bridge_shared::uuid_v4()[..8]
                );

                servers.push(ServerProfileExport {
                    id,
                    name: display_name,
                    host: mapped.host,
                    port: mapped.port,
                    username: mapped.username,
                    protocol: Some(mapped.protocol),
                    initial_path: mapped.initial_path,
                    local_initial_path: None,
                    color: None,
                    last_connected: None,
                    options: mapped.options,
                    provider_id: None,
                    credential: mapped.password,
                    has_stored_credential: None,
                    public_url_base: None,
                    ..Default::default()
                });
            }
            None => {
                let reason = format!("unsupported FSProtocol={safe_fs_protocol}");
                skipped.push(WinScpSkippedSession {
                    name: crate::bridge_shared::sanitize_warning_name(name, "WinSCP session"),
                    fs_protocol: safe_fs_protocol,
                    reason,
                });
            }
        }
    }

    Ok(WinScpImportResult {
        servers,
        skipped,
        warnings,
        source_path: config_path.display().to_string(),
        total_sessions,
    })
}

// ============ WinSCP password obfuscation (for export) ============

/// Encode a single byte as two hex nibbles using WinSCP's algorithm.
fn enc_next_char(byte: u8) -> String {
    let encoded = (!byte) ^ PWALG_SIMPLE_MAGIC;
    format!("{:02X}", encoded)
}

/// Obfuscate a password using WinSCP's algorithm (for export).
///
/// The `key` parameter is `username + hostname` (concatenated).
pub fn obfuscate_winscp_password(password: &str, key: &str) -> String {
    let full_text = format!("{}{}", key, password);
    let mut result = String::new();

    // Flag byte: 0xFF (extended format)
    result.push_str(&enc_next_char(PWALG_SIMPLE_FLAG));

    if full_text.len() > 255 {
        // Version 0x02: 16-bit length (big-endian)
        result.push_str(&enc_next_char(0x02));
        result.push_str(&enc_next_char((full_text.len() >> 8) as u8));
        result.push_str(&enc_next_char((full_text.len() & 0xFF) as u8));
    } else {
        // Version 0x00: 8-bit length
        result.push_str(&enc_next_char(0x00));
        result.push_str(&enc_next_char(full_text.len() as u8));
    }

    // Random shift (0 for deterministic output)
    let shift: u8 = 0;
    result.push_str(&enc_next_char(shift));

    // Encode the full text (key + password)
    for byte in full_text.bytes() {
        result.push_str(&enc_next_char(byte));
    }

    result
}

// ============ Export ============

/// Server data for WinSCP export.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WinScpExportServer {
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
    #[serde(default)]
    pub provider_id: Option<String>,
    pub initial_path: Option<String>,
}

/// Export AeroFTP server profiles to WinSCP.ini format.
///
/// Returns the number of successfully exported servers.
pub fn export_winscp(
    servers: &[WinScpExportServer],
    passwords: &std::collections::HashMap<String, String>,
    output_path: &Path,
) -> Result<crate::bridge_shared::BridgeExportOutcome, String> {
    let mut ini = String::from("; WinSCP session file exported by AeroFTP\n\n");
    let mut outcome = crate::bridge_shared::BridgeExportOutcome::default();
    // A second `[Sessions\<name>]` is not a second session, and
    // `[Sessions\Default%20Settings]` is WinSCP's default session, which the
    // import skips: a profile called that would set the defaults instead.
    let mut names = crate::bridge_shared::ExportEntryNames::ignoring_case(
        servers.iter().map(|s| winscp_session_name(&s.name)),
    )
    .with_taken([winscp_session_name("Default Settings")]);

    for server in servers {
        let protocol = server.protocol.as_deref().unwrap_or("ftp");

        // Map AeroFTP protocol to WinSCP FSProtocol + Ftps
        // FTP follows the TLS mode the connection uses
        // (`bridge_shared::ftp_tls_mode_for_export`): WinSCP's Ftps=1 is
        // implicit, 3 explicit. It has no "TLS if available", so that mode
        // requires TLS rather than export a session that sends the password
        // in clear where AeroFTP would have encrypted it.
        let (fs_protocol, ftps) = match protocol {
            "scp" => (0u32, 0u32),
            "sftp" => {
                let fallback_off = server
                    .options
                    .as_ref()
                    .and_then(|o| o.get("allowScpFallback"))
                    .and_then(|v| v.as_bool())
                    == Some(false);
                (if fallback_off { 2 } else { 1 }, 0)
            }
            "ftp" | "ftps" => match crate::bridge_shared::ftp_tls_mode_for_export(
                protocol,
                server.options.as_ref(),
            ) {
                Some("implicit") => (5, 1),
                Some("explicit") | Some("explicit_if_available") => (5, 3),
                _ => (5, 0),
            },
            "webdav" => {
                // The scheme the profile connects with, derived through
                // `WebDavConfig::from_provider_config` so `http://` / `https://`
                // host prefixes, every scheme option spelling (`webdavScheme`,
                // `tls_mode`, `tlsMode`, `ftpsMode`), and automatic local/Filen
                // HTTP hosts (`nas.local:8080`, `192.168.x.x:8080`, `localhost`)
                // match the connection URL AeroFTP builds.
                let mut extra = HashMap::new();
                let profile = serde_json::json!({
                    "options": server.options.clone().unwrap_or(serde_json::Value::Null),
                });
                crate::profile_loader::apply_profile_options(&mut extra, &profile);
                let config = crate::providers::ProviderConfig {
                    name: server.name.clone(),
                    provider_type: crate::providers::ProviderType::WebDav,
                    host: server.host.trim().to_string(),
                    port: u16::try_from(server.port).ok().filter(|p| *p > 0),
                    username: Some(server.username.clone()).filter(|u| !u.is_empty()),
                    password: None,
                    initial_path: server.initial_path.clone(),
                    extra,
                };
                let use_ssl = crate::providers::WebDavConfig::from_provider_config(&config)
                    .map(|dav| {
                        dav.url
                            .get(..8)
                            .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
                    })
                    .unwrap_or(server.port != 80);
                if use_ssl {
                    (6, 1)
                } else {
                    (6, 0)
                }
            }
            "s3" => (7, 1),
            _ => continue, // Skip unsupported protocols
        };

        let (export_host, export_port) = if protocol == "s3" {
            if let Err(reason) = crate::bridge_shared::export_line_value("host", &server.host) {
                outcome.skip(&server.name, reason);
                continue;
            }
            match crate::bridge_shared::resolve_export_endpoint(
                "s3",
                &server.host,
                server.port,
                &server.username,
                server.options.as_ref(),
                server.provider_id.as_deref(),
            ) {
                Ok(Some(endpoint)) if !endpoint.is_tls() => {
                    outcome.skip(
                        &server.name,
                        "WinSCP cannot preserve a non-HTTPS S3 endpoint",
                    );
                    continue;
                }
                Ok(Some(endpoint)) if !endpoint.path.is_empty() => {
                    outcome.skip(
                        &server.name,
                        "WinSCP cannot preserve an S3 endpoint base path",
                    );
                    continue;
                }
                Ok(Some(endpoint)) => {
                    let port = u32::from(endpoint.effective_port());
                    (endpoint.host, port)
                }
                Ok(None) => ("s3.amazonaws.com".to_string(), 443),
                Err(reason) => {
                    outcome.skip(&server.name, reason);
                    continue;
                }
            }
        } else {
            (server.host.clone(), server.port)
        };

        let initial_path = server.initial_path.as_deref().filter(|p| !p.is_empty());
        let region = if protocol == "s3" {
            crate::bridge_shared::s3_export_region(
                &server.host,
                server.options.as_ref(),
                server.provider_id.as_deref(),
            )
            .or_else(|| {
                server
                    .options
                    .as_ref()
                    .and_then(|o| o.get("region"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
        } else {
            None
        };
        // Every value is checked before any of it is written: a line break in
        // one would add keys of its own to the session (or a section after
        // it). They are refused, not stripped: a value with its break removed
        // is another host or folder than the profile holds. The session name
        // needs no check: `winscp_session_name` percent-encodes it.
        let line = crate::bridge_shared::export_line_value;
        let unwritable = line("host", &export_host)
            .and_then(|()| line("user name", &server.username))
            .and_then(|()| line("initial folder", initial_path.unwrap_or("")))
            .and_then(|()| line("region", region.as_deref().unwrap_or("")));
        if let Err(reason) = unwritable {
            outcome.skip(&server.name, reason);
            continue;
        }

        let encoded_name = names.claim(&winscp_session_name(&server.name));

        ini.push_str(&format!("[Sessions\\{}]\n", encoded_name));
        ini.push_str(&format!("HostName={}\n", export_host));
        ini.push_str(&format!("PortNumber={}\n", export_port));
        ini.push_str(&format!("UserName={}\n", server.username));
        ini.push_str(&format!("FSProtocol={}\n", fs_protocol));
        ini.push_str(&format!("Ftps={}\n", ftps));

        // Password
        if let Some(password) = crate::bridge_shared::export_secret(passwords, &server.id) {
            let key = format!("{}{}", server.username, export_host);
            let obfuscated = obfuscate_winscp_password(password, &key);
            ini.push_str(&format!("Password={}\n", obfuscated));
        }

        // Remote directory
        if let Some(path) = initial_path {
            ini.push_str(&format!("RemoteDirectory={}\n", path));
        }

        // S3-specific options
        if protocol == "s3" {
            if let Some(ref region) = region {
                ini.push_str(&format!("S3DefaultRegion={}\n", region));
            }
            if let Some(ref opts) = server.options {
                if opts
                    .get("forcePathStyle")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    ini.push_str("S3UrlStyle=1\n");
                }
            }
        }

        ini.push('\n');
        outcome.exported += 1;
    }

    crate::bridge_shared::write_export(outcome.exported, output_path, ini.as_bytes())
        .map_err(|e| format!("Write WinSCP config: {}", e))?;

    Ok(outcome)
}

// uuid_v4 now lives in `crate::bridge_shared` (Refactor 6).

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_url_decode() {
        assert_eq!(url_decode("Hello%20World"), "Hello World");
        assert_eq!(url_decode("test%25value"), "test%value");
        assert_eq!(url_decode("no-encoding"), "no-encoding");
        assert_eq!(url_decode("bad%zz"), "bad%zz");
    }

    /// A non-ASCII name as WinSCP writes it carries the UTF-8 BOM, which is
    /// a marker and not part of the name: it used to come in as a leading
    /// U+FEFF.
    #[test]
    fn test_url_decode_strips_winscp_utf8_bom() {
        assert_eq!(url_decode("%EF%BB%BFCaf%C3%A9"), "Café");
        assert_eq!(
            url_decode("%EF%BB%BFProduction/%E6%97%A5%E6%9C%AC%20lab"),
            "Production/日本 lab"
        );
        // Without the BOM, UTF-8 bytes still read as UTF-8.
        assert_eq!(url_decode("Caf%C3%A9"), "Café");
    }

    /// The session name WinSCP's `MungeStr` writes: PuTTY's escape set on
    /// the bytes, and the UTF-8 BOM in front of a non-ASCII name only.
    #[test]
    fn test_winscp_session_name_is_what_winscp_writes() {
        for (c, escaped) in [
            (' ', "%20"),
            ('\\', "%5C"),
            ('*', "%2A"),
            ('?', "%3F"),
            ('%', "%25"),
            ('\t', "%09"),
            ('\n', "%0A"),
            ('\u{7f}', "%7F"),
        ] {
            assert_eq!(winscp_session_name(&format!("a{c}")), format!("a{escaped}"));
        }
        for byte in 0x21..=0x7eu8 {
            if matches!(byte, b'\\' | b'*' | b'?' | b'%') {
                continue;
            }
            let pair = format!("{0}{0}", char::from(byte));
            assert_eq!(
                winscp_session_name(&pair),
                pair.replacen('.', "%2E", 1),
                "byte {byte:#04x}"
            );
        }
        assert_eq!(winscp_session_name("My Server"), "My%20Server");
        assert_eq!(winscp_session_name("Production/Web"), "Production/Web");
        assert_eq!(winscp_session_name(".hidden"), "%2Ehidden");
        assert_eq!(winscp_session_name("prod.db"), "prod.db");
        assert_eq!(winscp_session_name("Café"), "%EF%BB%BFCaf%C3%A9");
        assert_eq!(winscp_session_name("€"), "%EF%BB%BF%E2%82%AC");
        assert_eq!(
            winscp_session_name("日本 lab"),
            "%EF%BB%BF%E6%97%A5%E6%9C%AC%20lab"
        );
        // The escape runs over the BOM too: a `.` after it is not first.
        assert_eq!(winscp_session_name(".é"), "%EF%BB%BF.%C3%A9");
    }

    /// Export then import gives each name back, non-ASCII and INI-looking
    /// characters included (a folder session comes back as its last segment,
    /// which is how the importer names it), and every section name is one
    /// line that starts with `[Sessions\` and ends with `]`.
    #[test]
    fn test_export_import_session_name_roundtrip() {
        let names = [
            "My Server",
            "Café",
            "日本 lab",
            "Production/Web Server",
            "x[1]=y;z",
            ".hidden",
            "100% *?",
            "tab\there",
            "back\\slash",
        ];
        let servers: Vec<WinScpExportServer> = names
            .iter()
            .enumerate()
            .map(|(i, n)| WinScpExportServer {
                id: format!("id-{i}"),
                name: n.to_string(),
                host: "sftp.example.com".to_string(),
                port: 22,
                username: "u".to_string(),
                protocol: Some("sftp".to_string()),
                options: None,
                provider_id: None,
                initial_path: None,
            })
            .collect();
        let out = std::env::temp_dir().join(format!(
            "aeroftp-winscp-names-{}.ini",
            crate::bridge_shared::uuid_v4()
        ));
        assert_eq!(
            export_winscp(&servers, &HashMap::new(), &out)
                .unwrap()
                .exported,
            names.len()
        );
        let ini = std::fs::read_to_string(&out).unwrap();
        let back = import_winscp(&out).unwrap();
        std::fs::remove_file(&out).ok();

        assert!(!ini.contains('\u{feff}') && ini.is_ascii(), "{ini}");
        assert_eq!(
            ini.lines().filter(|l| l.starts_with("[Sessions\\")).count(),
            names.len()
        );
        let mut got: Vec<&str> = back.servers.iter().map(|s| s.name.as_str()).collect();
        let mut want: Vec<&str> = names
            .iter()
            .map(|n| n.rsplit('/').next().unwrap())
            .collect();
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want);
    }

    // CLAUDE-AV-B9-01: a crafted WinSCP.ini must not panic the importer.
    #[test]
    fn decode_winscp_password_non_boundary_key_does_not_panic() {
        // Emit a byte through WinSCP's public de-obfuscation so `dec_next_char`
        // reproduces it: `dec_next_char` returns `!enc ^ MAGIC`, so to get `out`
        // we store `enc = !(out ^ MAGIC)` as two hex nibbles.
        fn enc_stream(bytes: &[u8]) -> String {
            bytes
                .iter()
                .map(|out| format!("{:02X}", !(*out ^ PWALG_SIMPLE_MAGIC)))
                .collect()
        }
        // Extended format (flag 0xFF), version!=2 -> 8-bit length, zero padding
        // shift, then the 3-byte UTF-8 plaintext "xé" (78 C3 A9). With key "ab"
        // (len 2), byte index 2 is the continuation byte of 'é' -> not a char
        // boundary, so a raw `decoded[key.len()..]` slice would panic.
        let hex = enc_stream(&[0xFF, 0x00, 0x03, 0x00, 0x78, 0xC3, 0xA9]);
        let out = decode_winscp_password(&hex, "ab").expect("must return Ok, not panic");
        assert_eq!(out, "xé"); // prefix can't be stripped safely -> raw decoded
    }

    #[test]
    fn test_parse_winscp_ini_basic() {
        let ini = r#"
[Sessions\My%20Server]
HostName=example.com
PortNumber=22
UserName=admin
FSProtocol=2
Ftps=0

[Sessions\Default%20Settings]
HostName=
PortNumber=22
"#;
        let sessions = parse_winscp_ini(ini);
        assert_eq!(sessions.len(), 1);
        assert!(sessions.contains_key("My Server"));
        let s = &sessions["My Server"];
        assert_eq!(s.get("HostName").unwrap(), "example.com");
        assert_eq!(s.get("UserName").unwrap(), "admin");
    }

    #[test]
    fn test_parse_winscp_ini_folders() {
        let ini = r#"
[Sessions\Production/Web%20Server]
HostName=web.example.com
PortNumber=22
UserName=deploy
FSProtocol=1
"#;
        let sessions = parse_winscp_ini(ini);
        assert_eq!(sessions.len(), 1);
        assert!(sessions.contains_key("Production/Web Server"));
    }

    #[test]
    fn test_map_session_sftp() {
        let mut fields = HashMap::new();
        fields.insert("HostName".to_string(), "example.com".to_string());
        fields.insert("PortNumber".to_string(), "22".to_string());
        fields.insert("UserName".to_string(), "admin".to_string());
        fields.insert("FSProtocol".to_string(), "2".to_string());
        fields.insert("Ftps".to_string(), "0".to_string());

        let mapped = map_session("test", &fields).unwrap();
        assert_eq!(mapped.protocol, "sftp");
        assert_eq!(mapped.port, 22);
    }

    /// WinSCP's 0 is SCP only, 1 SFTP with SCP fallback (its default) and 2
    /// SFTP only; export writes each back as it came.
    #[test]
    fn winscp_scp_and_sftp_fallback_modes_round_trip() {
        let mapped = |fs: &str| {
            let mut fields = HashMap::new();
            fields.insert("HostName".to_string(), "router.lan".to_string());
            fields.insert("UserName".to_string(), "root".to_string());
            if !fs.is_empty() {
                fields.insert("FSProtocol".to_string(), fs.to_string());
            }
            map_session("s", &fields).unwrap()
        };
        let fallback = |m: &MappedProfile| {
            m.options
                .as_ref()
                .and_then(|o| o.get("allowScpFallback"))
                .and_then(|v| v.as_bool())
        };
        let scp = mapped("0");
        assert_eq!((scp.protocol.as_str(), scp.port), ("scp", 22));
        let with_fallback = mapped("1");
        assert_eq!(with_fallback.protocol, "sftp");
        assert_eq!(fallback(&with_fallback), None, "on is the default");
        assert_eq!(fallback(&mapped("")), None, "an absent FSProtocol is 1");
        let only = mapped("2");
        assert_eq!(only.protocol, "sftp");
        assert_eq!(fallback(&only), Some(false));

        let server = |protocol: &str, options: Option<serde_json::Value>| WinScpExportServer {
            id: format!("id-{protocol}-{}", options.is_some()),
            name: format!("{protocol} {}", options.is_some()),
            host: "router.lan".to_string(),
            port: 22,
            username: "root".to_string(),
            protocol: Some(protocol.to_string()),
            options,
            provider_id: None,
            initial_path: None,
        };
        let servers = vec![
            server("scp", None),
            server("sftp", None),
            server(
                "sftp",
                Some(serde_json::json!({ "allowScpFallback": false })),
            ),
        ];
        let out = std::env::temp_dir().join(format!(
            "aeroftp-winscp-scp-{}.ini",
            crate::bridge_shared::uuid_v4()
        ));
        assert_eq!(
            export_winscp(&servers, &HashMap::new(), &out)
                .unwrap()
                .exported,
            3
        );
        let ini = std::fs::read_to_string(&out).unwrap();
        std::fs::remove_file(&out).ok();
        let protocols: Vec<&str> = ini
            .lines()
            .filter(|l| l.starts_with("FSProtocol="))
            .collect();
        assert_eq!(
            protocols,
            ["FSProtocol=0", "FSProtocol=1", "FSProtocol=2"],
            "{ini}"
        );
    }

    #[test]
    fn test_map_session_ftp() {
        let mut fields = HashMap::new();
        fields.insert("HostName".to_string(), "ftp.example.com".to_string());
        fields.insert("PortNumber".to_string(), "21".to_string());
        fields.insert("UserName".to_string(), "user".to_string());
        fields.insert("FSProtocol".to_string(), "5".to_string());
        fields.insert("Ftps".to_string(), "0".to_string());

        let mapped = map_session("test", &fields).unwrap();
        assert_eq!(mapped.protocol, "ftp");
        assert_eq!(mapped.port, 21);
    }

    #[test]
    fn test_map_session_ftps_explicit_stores_tls_mode() {
        let mut fields = HashMap::new();
        fields.insert("HostName".to_string(), "secure.example.com".to_string());
        fields.insert("FSProtocol".to_string(), "5".to_string());
        fields.insert("Ftps".to_string(), "3".to_string());

        let mapped = map_session("test", &fields).unwrap();
        assert_eq!(mapped.protocol, "ftps");
        assert_eq!(mapped.port, 21);
        // Stored under the key the connection reads, or the site on port 21
        // would be opened as implicit FTPS.
        assert_eq!(
            mapped.options.as_ref().and_then(|o| o.get("tlsMode")),
            Some(&serde_json::json!("explicit"))
        );
    }

    #[test]
    fn test_map_session_ftps_implicit() {
        let mut fields = HashMap::new();
        fields.insert("HostName".to_string(), "secure.example.com".to_string());
        fields.insert("FSProtocol".to_string(), "5".to_string());
        fields.insert("Ftps".to_string(), "1".to_string());

        let mapped = map_session("test", &fields).unwrap();
        assert_eq!(mapped.protocol, "ftps");
        assert_eq!(mapped.port, 990);
    }

    #[test]
    fn test_map_session_webdav_https() {
        let mut fields = HashMap::new();
        fields.insert("HostName".to_string(), "cloud.example.com".to_string());
        fields.insert("FSProtocol".to_string(), "6".to_string());
        fields.insert("Ftps".to_string(), "1".to_string());

        let mapped = map_session("test", &fields).unwrap();
        assert_eq!(mapped.protocol, "webdav");
        assert_eq!(mapped.port, 443);
        let scheme = |mapped: &MappedProfile| {
            mapped
                .options
                .as_ref()
                .and_then(|o| o.get("webdavScheme"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        assert_eq!(scheme(&mapped).as_deref(), Some("https"));
        assert!(mapped.options.as_ref().unwrap().get("useSsl").is_none());

        // An HTTPS site on another port keeps HTTPS, and plain HTTP is kept
        // as such (an import then offers to reset it, #1506 Requested 198).
        fields.insert("PortNumber".to_string(), "8443".to_string());
        assert_eq!(
            scheme(&map_session("test", &fields).unwrap()).as_deref(),
            Some("https")
        );
        fields.insert("Ftps".to_string(), "0".to_string());
        assert_eq!(
            scheme(&map_session("test", &fields).unwrap()).as_deref(),
            Some("http")
        );
    }

    #[test]
    fn test_map_session_s3() {
        let mut fields = HashMap::new();
        fields.insert("HostName".to_string(), "s3.amazonaws.com".to_string());
        fields.insert("UserName".to_string(), "AKIAIOSFODNN7EXAMPLE".to_string());
        fields.insert("FSProtocol".to_string(), "7".to_string());
        fields.insert("Ftps".to_string(), "1".to_string());
        fields.insert("S3DefaultRegion".to_string(), "us-east-1".to_string());

        let mapped = map_session("test", &fields).unwrap();
        assert_eq!(mapped.protocol, "s3");
        assert_eq!(mapped.port, 443);
        let opts = mapped.options.unwrap();
        assert_eq!(opts.get("region").unwrap().as_str().unwrap(), "us-east-1");
    }

    #[test]
    fn test_map_session_default_port() {
        let mut fields = HashMap::new();
        fields.insert("HostName".to_string(), "example.com".to_string());
        fields.insert("FSProtocol".to_string(), "2".to_string());
        // No PortNumber -> should use default 22

        let mapped = map_session("test", &fields).unwrap();
        assert_eq!(mapped.port, 22);
    }

    #[test]
    fn test_map_session_no_host() {
        let fields = HashMap::new();
        // No HostName -> should return None
        assert!(map_session("test", &fields).is_none());
    }

    #[test]
    fn test_password_plain_preferred() {
        let mut fields = HashMap::new();
        fields.insert("HostName".to_string(), "example.com".to_string());
        fields.insert("UserName".to_string(), "user".to_string());
        fields.insert("FSProtocol".to_string(), "2".to_string());
        fields.insert("PasswordPlain".to_string(), "mysecret".to_string());
        fields.insert("Password".to_string(), "AABBCCDD".to_string());

        let mapped = map_session("test", &fields).unwrap();
        assert_eq!(mapped.password.unwrap(), "mysecret");
    }

    #[test]
    fn proxy_and_active_ftp_sessions_import_with_explicit_warnings() {
        let mut ini = String::new();
        for method in 0..=5 {
            ini.push_str(&format!(
                "[Sessions\\Proxy{method}]\nHostName=proxy{method}.example.com\nUserName=user\nFSProtocol=2\nProxyMethod={method}\n"
            ));
        }
        ini.push_str(
            "[Sessions\\ActiveFTP]\nHostName=ftp.example.com\nUserName=user\nFSProtocol=5\nFtpPasvMode=0\n[Sessions\\PassiveFTP]\nHostName=passive.example.com\nUserName=user\nFSProtocol=5\nFtpPasvMode=1\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        std::fs::write(&path, ini).unwrap();

        let result = import_winscp(&path).unwrap();
        assert_eq!(result.servers.len(), 8);
        assert!(result.skipped.is_empty());
        assert_eq!(result.warnings.len(), 6);
        for (method, kind) in [
            (1, "SOCKS4"),
            (2, "SOCKS5"),
            (3, "HTTP"),
            (4, "Telnet"),
            (5, "local command"),
        ] {
            let warning = result
                .warnings
                .iter()
                .find(|warning| warning.name == format!("Proxy{method}"))
                .unwrap_or_else(|| panic!("missing proxy warning for method {method}"));
            assert!(warning.reason.contains(kind), "{}", warning.reason);
            assert!(warning.reason.contains("connect directly"));
        }
        let active = result
            .warnings
            .iter()
            .find(|warning| warning.name == "ActiveFTP")
            .expect("active FTP warning");
        assert!(active.reason.contains("active FTP"));
        assert!(!result
            .warnings
            .iter()
            .any(|warning| { warning.name == "Proxy0" || warning.name == "PassiveFTP" }));
    }

    #[test]
    fn ftp_proxy_logon_type_is_warned_beside_a_generic_proxy_and_ssh_proxy_method() {
        let ini = concat!(
            "[Sessions\\FtpProxy]\nHostName=ftp.example.com\nUserName=user\nFSProtocol=5\nProxyMethod=0\nFtpProxyLogonType=2\n",
            "[Sessions\\SshProxy]\nHostName=ssh.example.com\nUserName=user\nFSProtocol=2\nProxyMethod=6\n",
            "[Sessions\\UnknownMethod]\nHostName=ssh2.example.com\nUserName=user\nFSProtocol=2\nProxyMethod=7\n",
            "[Sessions\\Both]\nHostName=ftp2.example.com\nUserName=user\nFSProtocol=5\nProxyMethod=3\nFtpProxyLogonType=2\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        std::fs::write(&path, ini).unwrap();

        let result = import_winscp(&path).unwrap();
        assert_eq!(result.servers.len(), 4);
        assert_eq!(result.warnings.len(), 5);
        assert!(result.warnings.iter().any(|warning| {
            warning.name == "FtpProxy" && warning.reason.contains("FTP proxy logon type 2")
        }));
        assert!(result.warnings.iter().any(|warning| {
            warning.name == "SshProxy" && warning.reason.contains("SSH TCP/IP")
        }));
        assert!(result.warnings.iter().any(|warning| {
            warning.name == "UnknownMethod" && warning.reason.contains("unknown proxy method 7")
        }));
        let both: Vec<_> = result
            .warnings
            .iter()
            .filter(|warning| warning.name == "Both")
            .collect();
        assert_eq!(both.len(), 2);
        assert!(both.iter().any(|warning| warning.reason.contains("HTTP")));
        assert!(both
            .iter()
            .any(|warning| warning.reason.contains("FTP proxy logon type 2")));
    }

    #[test]
    fn ftp_suppresses_non_ftp_proxy_methods_while_sftp_still_warns() {
        let ini = concat!(
            "[Sessions\\FtpTelnet]\nHostName=ftp.example.com\nUserName=user\nFSProtocol=5\nProxyMethod=4\nFtpProxyLogonType=0\n",
            "[Sessions\\SftpTelnet]\nHostName=sftp.example.com\nUserName=user\nFSProtocol=2\nProxyMethod=4\n",
            "[Sessions\\FtpHttpAndLogon]\nHostName=ftp2.example.com\nUserName=user\nFSProtocol=5\nProxyMethod=3\nFtpProxyLogonType=2\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        std::fs::write(&path, ini).unwrap();

        let result = import_winscp(&path).unwrap();
        assert_eq!(result.servers.len(), 3);
        assert!(
            !result.warnings.iter().any(|w| w.name == "FtpTelnet"),
            "FTP must not warn on Telnet proxy when FtpProxyLogonType=0"
        );
        assert!(result
            .warnings
            .iter()
            .any(|w| w.name == "SftpTelnet" && w.reason.contains("Telnet")));
        let both: Vec<_> = result
            .warnings
            .iter()
            .filter(|w| w.name == "FtpHttpAndLogon")
            .collect();
        assert_eq!(both.len(), 2);
        assert!(both.iter().any(|w| w.reason.contains("HTTP")));
        assert!(both
            .iter()
            .any(|w| w.reason.contains("FTP proxy logon type 2")));
    }

    #[test]
    fn ssh_tunnel_sessions_import_with_a_direct_connection_warning() {
        let ini = concat!(
            "[Sessions\\Tunnelled]\nHostName=10.0.0.5\nUserName=user\nFSProtocol=2\nTunnel=1\nTunnelHostName=bastion.example.com\nTunnelUserName=jump\n",
            "[Sessions\\Direct]\nHostName=direct.example.com\nUserName=user\nFSProtocol=5\nTunnel=0\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        std::fs::write(&path, ini).unwrap();

        let result = import_winscp(&path).unwrap();
        assert_eq!(result.servers.len(), 2);
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(result.warnings[0].name, "Tunnelled");
        assert!(result.warnings[0].reason.contains("SSH tunnel"));
        assert!(result.warnings[0].reason.contains("connect directly"));
        assert!(!result.warnings[0].reason.contains("bastion"));
        assert!(!result.warnings[0].reason.contains("jump"));
    }

    /// Two profiles of one name (a list saved before names were unique) were
    /// written as `[Sessions\Lab]` twice, both with the second one's
    /// password, and two sections of one name are one session.
    #[test]
    fn two_profiles_of_one_name_export_as_two_sessions_each_with_its_own_password() {
        let (servers, passwords) = crate::bridge_shared::two_profiles_named_lab::<WinScpExportServer>(
            serde_json::json!({"host": "a.example.com", "port": 22, "username": "u", "protocol": "sftp"}),
            serde_json::json!({"host": "b.example.com", "port": 22, "username": "u", "protocol": "sftp"}),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        assert_eq!(
            export_winscp(&servers, &passwords, &path).unwrap().exported,
            2
        );
        let back = import_winscp(&path).unwrap();
        assert_eq!(
            crate::bridge_shared::names_hosts_secrets(&back.servers),
            crate::bridge_shared::owned3(&[
                ("Lab", "a.example.com", "secret-a"),
                ("Lab-2", "b.example.com", "secret-b"),
            ])
        );
    }

    /// `[Sessions\Default%20Settings]` is WinSCP's default session, which the
    /// import skips: a profile called that, in any case, set the defaults
    /// instead of adding a session.
    #[test]
    fn a_profile_named_default_settings_is_not_written_onto_the_defaults() {
        let servers: Vec<WinScpExportServer> =
            [("id-a", "Default Settings"), ("id-b", "default settings")]
                .into_iter()
                .map(|(id, name)| {
                    serde_json::from_value(serde_json::json!({
                        "id": id, "name": name, "host": format!("{id}.example.com"),
                        "port": 21, "username": "u", "protocol": "ftp"
                    }))
                    .unwrap()
                })
                .collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        assert_eq!(
            export_winscp(&servers, &HashMap::new(), &path)
                .unwrap()
                .exported,
            2
        );
        let ini = std::fs::read_to_string(&path).unwrap();
        assert!(
            !ini.to_lowercase()
                .contains("[sessions\\default%20settings]"),
            "{ini}"
        );
        let mut back: Vec<String> = import_winscp(&path)
            .unwrap()
            .servers
            .into_iter()
            .map(|s| s.name)
            .collect();
        back.sort();
        assert_eq!(back, ["Default Settings-2", "default settings-3"]);
    }

    #[test]
    fn winscp_bridge_import_resets_plain_http_webdav_unless_kept_and_connects_over_https() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        std::fs::write(
            &path,
            "[Sessions\\Public%20WebDAV]\r\nHostName=dav.example.com\r\nPortNumber=8080\r\nUserName=alice\r\nPasswordPlain=secret\r\nFSProtocol=6\r\nFtps=0\r\n",
        )
        .unwrap();

        let imported = import_winscp(&path).unwrap();
        assert_eq!(imported.servers.len(), 1);
        assert_eq!(
            imported.servers[0]
                .options
                .as_ref()
                .and_then(|o| o.get("webdavScheme"))
                .and_then(|v| v.as_str()),
            Some("http")
        );

        let parsed = serde_json::to_value(&imported).unwrap();
        let safe_response =
            crate::bridge_commands::finish_bridge_import("winscp", &parsed, Vec::new(), None)
                .unwrap();
        let safe_server = &safe_response["servers"][0];
        assert_eq!(safe_server["options"]["webdavScheme"], "https");
        assert_eq!(safe_server["relaxedOptions"]["webdavScheme"], "http");
        assert_eq!(
            safe_response["security"],
            serde_json::json!([{
                "fileIndex": 0,
                "name": "Public WebDAV",
                "reset": [{ "key": "webdavScheme", "value": "http" }],
                "kept": [],
            }])
        );

        let safe_config = crate::providers::ProviderConfig {
            name: "Public WebDAV".to_string(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: "dav.example.com".to_string(),
            port: Some(8080),
            username: Some("alice".to_string()),
            password: None,
            initial_path: None,
            extra: crate::profile_loader::profile_connection_extra(
                safe_server,
                crate::providers::ProviderType::WebDav,
                "dav.example.com",
            )
            .0,
        };
        let safe_dav = crate::providers::WebDavConfig::from_provider_config(&safe_config).unwrap();
        assert_eq!(safe_dav.url, "https://dav.example.com:8080");

        let kept_response = crate::bridge_commands::finish_bridge_import_with_policy(
            "winscp",
            &parsed,
            Vec::new(),
            None,
            &crate::profile_security::RelaxationPolicy::Keep(vec![
                crate::profile_security::KeptRelaxation {
                    file_index: 0,
                    key: "webdavScheme".into(),
                },
            ]),
        )
        .unwrap();
        let kept_server = &kept_response["servers"][0];
        assert_eq!(kept_server["options"]["webdavScheme"], "http");
        assert!(kept_server.get("relaxedOptions").is_none());
        assert_eq!(
            kept_response["security"],
            serde_json::json!([{
                "fileIndex": 0,
                "name": "Public WebDAV",
                "reset": [],
                "kept": [{ "key": "webdavScheme", "value": "http" }],
            }])
        );

        let kept_config = crate::providers::ProviderConfig {
            name: "Public WebDAV".to_string(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: "dav.example.com".to_string(),
            port: Some(8080),
            username: Some("alice".to_string()),
            password: None,
            initial_path: None,
            extra: crate::profile_loader::profile_connection_extra(
                kept_server,
                crate::providers::ProviderType::WebDav,
                "dav.example.com",
            )
            .0,
        };
        let kept_dav = crate::providers::WebDavConfig::from_provider_config(&kept_config).unwrap();
        assert_eq!(kept_dav.url, "http://dav.example.com:8080");
    }

    #[test]
    fn export_winscp_derives_webdav_scheme_from_webdav_config_rules() {
        let cases = [
            ("nas-auto-none", "nas.local", 8080, None, "Ftps=0"),
            (
                "nas-auto-opt",
                "nas.local",
                8080,
                Some(serde_json::json!({"webdavScheme": "auto"})),
                "Ftps=0",
            ),
            ("lan-ip", "192.168.1.20", 8080, None, "Ftps=0"),
            ("nas-443", "nas.local", 443, None, "Ftps=1"),
            (
                "nas-explicit-https",
                "nas.local",
                8080,
                Some(serde_json::json!({"webdavScheme": "https"})),
                "Ftps=1",
            ),
            ("cloud-auto-none", "cloud.example.com", 8080, None, "Ftps=1"),
            (
                "cloud-auto-opt",
                "cloud.example.com",
                8080,
                Some(serde_json::json!({"webdavScheme": "auto"})),
                "Ftps=1",
            ),
            ("cloud-port-80", "cloud.example.com", 80, None, "Ftps=0"),
            (
                "cloud-explicit-http",
                "cloud.example.com",
                8080,
                Some(serde_json::json!({"webdavScheme": "http"})),
                "Ftps=0",
            ),
        ];

        for (id, host, port, options, expected_ftps) in cases {
            let server: WinScpExportServer = serde_json::from_value(serde_json::json!({
                "id": id,
                "name": id,
                "host": host,
                "port": port,
                "username": "alice",
                "protocol": "webdav",
                "options": options,
            }))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("WinSCP.ini");
            assert_eq!(
                export_winscp(&[server], &HashMap::new(), &path)
                    .unwrap()
                    .exported,
                1
            );
            let ini = std::fs::read_to_string(&path).unwrap();
            assert!(
                ini.lines().any(|line| line.trim() == expected_ftps),
                "case {id} ({host}:{port}, options={options:?}) expected {expected_ftps}, got:\n{ini}"
            );
        }
    }

    /// The region was written raw, and the host, user and
    /// folder had their line breaks stripped, which exported another host or
    /// folder than the profile held, in silence. A line break in any of them
    /// now refuses the profile by name and field (a raw one would add keys
    /// such as `ProxyMethod=5` with a `ProxyLocalCommand` WinSCP runs);
    /// non-ASCII values and a folder with spaces still go out as they are.
    #[test]
    fn a_profile_whose_value_breaks_its_line_is_refused() {
        let payload = "ProxyLocalCommand=/tmp/run-me";
        let profile =
            |name: &str, host: &str, user: &str, path: &str, region: &str| -> WinScpExportServer {
                serde_json::from_value(serde_json::json!({
                    "id": format!("id-{name}"), "name": name, "host": host, "port": 443,
                    "username": user, "protocol": "s3", "initialPath": path,
                    "options": {"region": region},
                }))
                .unwrap()
            };
        for brk in crate::bridge_shared::LINE_BREAKS {
            let hostile = format!("x{brk}ProxyMethod=5{brk}{payload}");
            let servers = vec![
                profile("host", &hostile, "u", "/", "eu-west-1"),
                profile("user", "s3.example.com", &hostile, "/", "eu-west-1"),
                profile("path", "s3.example.com", "u", &hostile, "eu-west-1"),
                profile("region", "s3.example.com", "u", "/", &hostile),
                profile(
                    "Büro nas",
                    "s3.example.com",
                    "élodie",
                    "/Mes documents/été",
                    "région-1",
                ),
            ];
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("WinSCP.ini");
            let outcome = export_winscp(&servers, &HashMap::new(), &path).unwrap();
            assert_eq!(outcome.exported, 1, "{brk:?}: {:?}", outcome.skipped);
            let fields = ["host", "user name", "initial folder", "region"];
            assert_eq!(outcome.skipped.len(), fields.len(), "{:?}", outcome.skipped);
            for (skip, (server, field)) in outcome.skipped.iter().zip(servers.iter().zip(fields)) {
                assert_eq!(skip.name, server.name);
                assert!(
                    skip.reason.starts_with(&format!("its {field} ")),
                    "{}",
                    skip.reason
                );
                assert!(!skip.reason.contains(payload));
            }
            let ini = std::fs::read_to_string(&path).unwrap();
            crate::bridge_shared::assert_no_injected_line(&ini, payload);
            assert!(!ini.contains("ProxyMethod"), "{ini}");
            assert!(
                ini.contains("\nHostName=s3.example.com\nPortNumber=443\nUserName=élodie\n"),
                "{ini}"
            );
            assert!(
                ini.contains("\nRemoteDirectory=/Mes documents/été\n"),
                "{ini}"
            );
            assert!(ini.contains("\nS3DefaultRegion=région-1\n"), "{ini}");
        }
    }

    /// The old export stripped `[` and `]` from the host, user name and
    /// folder, so an IPv6 host or a folder with brackets went out as another
    /// server or folder. They are kept, and read back as written.
    #[test]
    fn a_bracketed_host_and_folder_go_out_and_come_back_as_written() {
        let servers: Vec<WinScpExportServer> = vec![serde_json::from_value(serde_json::json!({
            "id": "id-v6", "name": "v6", "host": "[::1]", "port": 22,
            "username": "u", "protocol": "sftp", "initialPath": "/archive/[2026]",
        }))
        .unwrap()];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        let outcome = export_winscp(&servers, &HashMap::new(), &path).unwrap();
        assert_eq!(outcome.exported, 1, "{:?}", outcome.skipped);
        let back = import_winscp(&path).unwrap();
        assert_eq!(back.servers.len(), 1, "skipped: {}", back.skipped.len());
        assert_eq!(back.servers[0].host, "[::1]");
        assert_eq!(
            back.servers[0].initial_path.as_deref(),
            Some("/archive/[2026]")
        );
    }

    #[test]
    fn webdav_and_s3_proxy_warnings_follow_winscp_neon_rules() {
        let ini = concat!(
            "[Sessions\\DavTelnetWithHost]\nHostName=dav.example.com\nUserName=u\nFSProtocol=6\nFtps=1\nProxyMethod=4\nProxyHost=proxy.corp\n",
            "[Sessions\\DavTelnetOmittedHost]\nHostName=dav2.example.com\nUserName=u\nFSProtocol=6\nFtps=1\nProxyMethod=4\n",
            "[Sessions\\DavTelnetEmptyHost]\nHostName=dav3.example.com\nUserName=u\nFSProtocol=6\nFtps=1\nProxyMethod=4\nProxyHost=\n",
            "[Sessions\\S3HttpOmittedHost]\nHostName=s3a.example.com\nUserName=u\nFSProtocol=7\nProxyMethod=HTTP\n",
            "[Sessions\\S3HttpEmptyHost]\nHostName=s3.example.com\nUserName=u\nFSProtocol=7\nProxyMethod=HTTP\nProxyHost=\n",
            "[Sessions\\S3Socks5]\nHostName=s3b.example.com\nUserName=u\nFSProtocol=7\nProxyMethod=2\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        std::fs::write(&path, ini).unwrap();

        let result = import_winscp(&path).unwrap();
        assert_eq!(result.servers.len(), 6);
        let warn_for = |name: &str| {
            result
                .warnings
                .iter()
                .filter(|w| w.name == name)
                .map(|w| w.reason.as_str())
                .collect::<Vec<_>>()
        };
        let dav_host = warn_for("DavTelnetWithHost");
        assert_eq!(dav_host.len(), 1);
        assert!(
            dav_host[0].contains("HTTP proxy method 4"),
            "{}",
            dav_host[0]
        );
        // Omitted `ProxyHost` retains WinSCP's default `"proxy"`, so neon configures HTTP proxy.
        let dav_omitted = warn_for("DavTelnetOmittedHost");
        assert_eq!(dav_omitted.len(), 1);
        assert!(dav_omitted[0].contains("HTTP proxy method 4"));
        let s3_omitted = warn_for("S3HttpOmittedHost");
        assert_eq!(s3_omitted.len(), 1);
        assert!(s3_omitted[0].contains("HTTP proxy method 3"));
        // Explicit `ProxyHost=` leaves ProxyHost empty, so neon configures no proxy.
        assert!(warn_for("DavTelnetEmptyHost").is_empty());
        assert!(warn_for("S3HttpEmptyHost").is_empty());
        let s3_socks = warn_for("S3Socks5");
        assert_eq!(s3_socks.len(), 1);
        assert!(
            s3_socks[0].contains("SOCKS5 proxy method 2"),
            "{}",
            s3_socks[0]
        );
    }

    #[test]
    fn bare_ipv6_uses_its_separate_port() {
        let fields = HashMap::from([
            ("HostName".to_string(), "2001:db8::abcd".to_string()),
            ("PortNumber".to_string(), "2222".to_string()),
            ("UserName".to_string(), "alice".to_string()),
            ("FSProtocol".to_string(), "2".to_string()),
        ]);
        let mapped = map_session("IPv6", &fields).unwrap();
        assert_eq!(mapped.host, "[2001:db8::abcd]");
        assert_eq!(mapped.port, 2222);

        let bracketed = HashMap::from([
            ("HostName".to_string(), "[2001:db8::abcd]".to_string()),
            ("PortNumber".to_string(), "2223".to_string()),
            ("FSProtocol".to_string(), "2".to_string()),
        ]);
        let mapped = map_session("Bracketed", &bracketed).unwrap();
        assert_eq!(mapped.host, "[2001:db8::abcd]");
        assert_eq!(mapped.port, 2223);
    }

    #[test]
    fn bare_user_host_overrides_account_and_keys_password_decoding() {
        let plain = HashMap::from([
            ("HostName".to_string(), "alice@nas.example.test".to_string()),
            ("UserName".to_string(), "bob".to_string()),
            ("PasswordPlain".to_string(), "plain-secret".to_string()),
            ("FSProtocol".to_string(), "2".to_string()),
        ]);
        let mapped = map_session("Plain", &plain).unwrap();
        assert_eq!(mapped.host, "nas.example.test");
        assert_eq!(mapped.username, "alice");
        assert_eq!(mapped.password.as_deref(), Some("plain-secret"));

        let encoded_password = obfuscate_winscp_password("encoded-secret", "alicenas.example.test");
        let encoded = HashMap::from([
            ("HostName".to_string(), "alice@nas.example.test".to_string()),
            ("UserName".to_string(), "bob".to_string()),
            ("Password".to_string(), encoded_password),
            ("FSProtocol".to_string(), "2".to_string()),
        ]);
        let mapped = map_session("Encoded", &encoded).unwrap();
        assert_eq!(mapped.username, "alice");
        assert_eq!(mapped.password.as_deref(), Some("encoded-secret"));
    }

    #[test]
    fn ipv4_mapped_loopback_is_skipped_only_with_a_tunnel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        std::fs::write(
            &path,
            concat!(
                "[Sessions\\TunMapped]\nHostName=[::ffff:127.0.0.1]\nUserName=u\nFSProtocol=2\nTunnel=on\n",
                "[Sessions\\DirectMapped]\nHostName=[::ffff:127.0.0.1]\nUserName=u\nFSProtocol=2\nTunnel=off\n",
            ),
        )
        .unwrap();

        let result = import_winscp(&path).unwrap();
        assert_eq!(result.servers.len(), 1);
        assert_eq!(result.servers[0].name, "DirectMapped");
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.skipped[0].name, "TunMapped");
        assert!(result.skipped[0].reason.contains("loopback"));
    }

    #[test]
    fn session_name_is_sanitized_before_folder_leaf_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        std::fs::write(
            &path,
            concat!(
                "[Sessions\\ftp%3A%2F%2Falice%3Apw%40host%3Ftoken%3Dprefix%2Fwscptokensentinel]\nHostName=host\nUserName=u\nFSProtocol=5\n",
                "[Sessions\\Work/Prod]\nHostName=prod.example.test\nUserName=u\nFSProtocol=5\n",
            ),
        )
        .unwrap();

        let result = import_winscp(&path).unwrap();
        assert_eq!(result.servers.len(), 2);
        let sanitized = result
            .servers
            .iter()
            .find(|server| server.host == "host")
            .unwrap();
        assert_eq!(sanitized.name, "host");
        assert!(!sanitized.id.contains("wscptokensentinel"));
        assert!(!sanitized.name.contains("wscptokensentinel"));
        let serialized = serde_json::to_string(&result.servers).unwrap();
        for secret in ["alice", "pw", "prefix", "wscptokensentinel"] {
            assert!(!serialized.contains(secret), "{serialized}");
        }
        assert!(result
            .servers
            .iter()
            .any(|server| server.host == "prod.example.test" && server.name == "Prod"));
    }

    #[test]
    fn export_root_aws_with_empty_host_writes_the_default_s3_address() {
        let server = WinScpExportServer {
            id: "root-aws".into(),
            name: "RootAws".into(),
            host: String::new(),
            port: 0,
            username: "DEMOKEY".into(),
            protocol: Some("s3".into()),
            options: None,
            provider_id: None,
            initial_path: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("WinSCP.ini");

        let outcome = export_winscp(&[server], &HashMap::new(), &out).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (1, 0));
        let ini = std::fs::read_to_string(&out).unwrap();
        assert!(ini.contains("HostName=s3.amazonaws.com\n"), "{ini}");
        assert!(ini.contains("PortNumber=443\n"), "{ini}");
    }

    #[test]
    fn export_empty_host_wasabi_uses_its_regional_preset_endpoint() {
        let server: WinScpExportServer = serde_json::from_value(serde_json::json!({
            "id": "wasabi",
            "name": "Wasabi",
            "host": "",
            "port": 443,
            "username": "DEMOKEY",
            "protocol": "s3",
            "options": {"region": "eu-west-1"},
            "providerId": "wasabi",
            "initialPath": null
        }))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("WinSCP.ini");

        let outcome = export_winscp(&[server], &HashMap::new(), &out).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (1, 0));
        let ini = std::fs::read_to_string(&out).unwrap();
        assert!(
            ini.contains("HostName=s3.eu-west-1.wasabisys.com\n"),
            "{ini}"
        );
        assert!(ini.contains("PortNumber=443\n"), "{ini}");
    }

    #[test]
    fn export_reports_an_s3_endpoint_base_path_it_cannot_hold() {
        let server = WinScpExportServer {
            id: "path".into(),
            name: "Path".into(),
            host: String::new(),
            port: 443,
            username: "DEMOKEY".into(),
            protocol: Some("s3".into()),
            options: Some(serde_json::json!({
                "endpoint": "https://objects.example.test:9000/gateway"
            })),
            provider_id: None,
            initial_path: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("WinSCP.ini");

        let outcome = export_winscp(&[server], &HashMap::new(), &out).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (0, 1));
        assert!(outcome.skipped[0].reason.contains("base path"));
        assert!(!out.exists());
    }

    #[test]
    fn named_winscp_booleans_and_proxy_methods_match_numeric_values() {
        let ini = concat!(
            "[Sessions\\NamedSocks5]\nHostName=sftp1.example.com\nUserName=u\nFSProtocol=2\nProxyMethod=SOCKS5\n",
            "[Sessions\\NumericSocks5]\nHostName=sftp2.example.com\nUserName=u\nFSProtocol=2\nProxyMethod=2\n",
            "[Sessions\\NamedNone]\nHostName=sftp3.example.com\nUserName=u\nFSProtocol=2\nProxyMethod=None\n",
            "[Sessions\\TunnelOn]\nHostName=sftp4.example.com\nUserName=u\nFSProtocol=2\nTunnel=on\n",
            "[Sessions\\TunnelOff]\nHostName=sftp5.example.com\nUserName=u\nFSProtocol=2\nTunnel=off\n",
            "[Sessions\\ActiveOff]\nHostName=ftp1.example.com\nUserName=u\nFSProtocol=5\nFtpPasvMode=off\n",
            "[Sessions\\PassiveOn]\nHostName=ftp2.example.com\nUserName=u\nFSProtocol=5\nFtpPasvMode=on\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WinSCP.ini");
        std::fs::write(&path, ini).unwrap();

        let result = import_winscp(&path).unwrap();
        assert_eq!(result.servers.len(), 7);
        let warn_for = |name: &str| {
            result
                .warnings
                .iter()
                .filter(|w| w.name == name)
                .map(|w| w.reason.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(warn_for("NamedSocks5"), warn_for("NumericSocks5"));
        assert_eq!(warn_for("NamedSocks5").len(), 1);
        assert!(warn_for("NamedSocks5")[0].contains("SOCKS5 proxy method 2"));
        assert!(warn_for("NamedNone").is_empty());

        let tunnel_on = warn_for("TunnelOn");
        assert_eq!(tunnel_on.len(), 1);
        assert!(tunnel_on[0].contains("SSH tunnel"));
        assert!(warn_for("TunnelOff").is_empty());

        let active_off = warn_for("ActiveOff");
        assert_eq!(active_off.len(), 1);
        assert!(active_off[0].contains("active FTP"));
        assert!(warn_for("PassiveOn").is_empty());

        // URL-shaped session name (after WinSCP percent-decoding) is redacted in warnings.
        let user = "wscpuser";
        let pw = "wscpTopSecretPw";
        let tok = "wscpSecretTok";
        let encoded = format!("ftp%3A%2F%2F{user}%3A{pw}%40ftp.example.com%3Ftoken%3D{tok}");
        let cred_ini = format!(
            "[Sessions\\{encoded}]\nHostName=ftp://{user}:{pw}@ftp.example.com?token={tok}\nUserName=u\nFSProtocol=5\nFtpPasvMode=0\n"
        );
        let cred_path = dir.path().join("WinSCP-cred.ini");
        std::fs::write(&cred_path, cred_ini).unwrap();
        let cred_res = import_winscp(&cred_path).unwrap();
        assert_eq!(cred_res.warnings.len(), 1);
        assert_eq!(cred_res.warnings[0].name, "ftp.example.com");
        assert_eq!(cred_res.servers[0].name, "ftp.example.com");
        assert_eq!(cred_res.servers[0].host, "ftp.example.com");
        let cred_json =
            serde_json::to_string(&(&cred_res.servers, &cred_res.skipped, &cred_res.warnings))
                .unwrap();
        for secret in [user, pw, tok] {
            assert!(!cred_json.contains(secret), "{secret} leaked: {cred_json}");
        }

        let skip_path = dir.path().join("WinSCP-cred-skip.ini");
        std::fs::write(
            &skip_path,
            format!("[Sessions\\{encoded}]\nHostName=ftp.example.com\nFSProtocol=99\n"),
        )
        .unwrap();
        let skip_res = import_winscp(&skip_path).unwrap();
        assert_eq!(skip_res.skipped[0].name, "ftp.example.com");
        assert_eq!(skip_res.skipped[0].fs_protocol, "99");
        let skip_json = serde_json::to_string(&skip_res.skipped).unwrap();
        for secret in [user, pw, tok] {
            assert!(!skip_json.contains(secret), "{secret} leaked: {skip_json}");
        }

        let invalid_protocol_path = dir.path().join("WinSCP-invalid-protocol.ini");
        std::fs::write(
            &invalid_protocol_path,
            format!(
                "[Sessions\\Tunnel]\nHostName=127.0.0.1\nFSProtocol=ftp://{user}:{pw}@ftp.example.com?token={tok}\nTunnel=1\n"
            ),
        )
        .unwrap();
        let invalid_protocol = import_winscp(&invalid_protocol_path).unwrap();
        assert_eq!(invalid_protocol.skipped[0].fs_protocol, "unknown");
        let invalid_json = serde_json::to_string(&invalid_protocol.skipped).unwrap();
        for secret in [user, pw, tok] {
            assert!(
                !invalid_json.contains(secret),
                "{secret} leaked: {invalid_json}"
            );
        }

        // Tunneled loopback targets (127.0.0.1 / localhost / [::1]) are skipped
        // so AeroFTP never points at the user's local machine; Tunnel=0 keeps them.
        let loop_ini = concat!(
            "[Sessions\\TunLoopV4]\nHostName=127.0.0.1\nUserName=u\nFSProtocol=2\nTunnel=1\nTunnelHostName=bastion.secret.invalid\n",
            "[Sessions\\TunLoopHost]\nHostName=localhost\nUserName=u\nFSProtocol=2\nTunnel=on\n",
            "[Sessions\\TunLoopV6]\nHostName=[::1]\nUserName=u\nFSProtocol=2\nTunnel=1\n",
            "[Sessions\\DirectLoop]\nHostName=127.0.0.1\nUserName=u\nFSProtocol=2\nTunnel=0\n",
        );
        let loop_path = dir.path().join("WinSCP-loop.ini");
        std::fs::write(&loop_path, loop_ini).unwrap();
        let loop_res = import_winscp(&loop_path).unwrap();
        let imported_names: Vec<&str> = loop_res.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(imported_names, vec!["DirectLoop"]);
        assert_eq!(loop_res.skipped.len(), 3);
        let skip_json = serde_json::to_string(&loop_res.skipped).unwrap();
        assert!(!skip_json.contains("bastion.secret.invalid"));
        for name in ["TunLoopV4", "TunLoopHost", "TunLoopV6"] {
            assert!(
                loop_res
                    .skipped
                    .iter()
                    .any(|s| s.name == name && s.reason.contains("loopback")),
                "expected loopback skip for {name}"
            );
        }
    }

    #[test]
    fn wasabi_export_writes_the_endpoint_region_and_keeps_custom_host_region() {
        for (stored, endpoint, expected_region) in [
            (
                "us-east-1",
                "https://s3.eu-central-1.wasabisys.com",
                "eu-central-1",
            ),
            (
                "us-west-1",
                "https://s3.custom-proxy.example.test",
                "us-west-1",
            ),
        ] {
            let server: WinScpExportServer = serde_json::from_value(serde_json::json!({
                "id": "w", "name": "wasabi", "host": "", "port": 443,
                "username": "AKW", "protocol": "s3", "providerId": "wasabi",
                "options": { "bucket": "b", "region": stored, "endpoint": endpoint }
            }))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("WinSCP.ini");
            let outcome = export_winscp(&[server], &HashMap::new(), &path).unwrap();
            assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
            let ini = std::fs::read_to_string(&path).unwrap();
            assert_eq!(ini.matches("S3DefaultRegion=").count(), 1, "{ini}");
            assert!(
                ini.contains(&format!("S3DefaultRegion={expected_region}\n")),
                "{ini}"
            );
            let host = endpoint.trim_start_matches("https://");
            assert!(ini.contains(&format!("HostName={host}\n")), "{ini}");
            if expected_region != stored {
                assert!(
                    !ini.contains(&format!("S3DefaultRegion={stored}\n")),
                    "{ini}"
                );
            }
        }
    }
}
