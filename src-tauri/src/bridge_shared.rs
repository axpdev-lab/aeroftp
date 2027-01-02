// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Shared primitives for the profile-bridge importers/exporters.
//!
//! Refactor 6 (APPENDIX-BRIDGE): the canonical helpers (`uuid_v4`,
//! `map_s3_provider`, `map_webdav_vendor`) used to be private duplicates
//! inside `rclone_import.rs` / `winscp_import.rs` / `filezilla_import.rs`.
//! Every bridge module (existing and new: aws, ssh, mc, cyberduck, s3cmd,
//! lftp, putty, mobaxterm, dreamweaver, kopia, duplicacy, restic) now points
//! here, so the provider tables are defined exactly once.
//!
//! Dependency philosophy of the repo: no extra crate where a focused scanner
//! suffices. The INI/XML helpers below intentionally replace `ini`/`plist`/
//! `quick-xml` for the regular subsets these tools emit.

use std::collections::HashMap;
use std::path::Path;

// ============ Identifiers ============

/// Simple UUID v4 generator (avoid pulling the `uuid` crate just for this).
///
/// Canonical implementation: the three legacy importers carried byte-identical
/// copies of this. Kept here as the single source.
pub(crate) fn uuid_v4() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let random_bytes = crate::crypto::random_bytes(16);

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&random_bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant 10xx

    let time_bytes = (seed as u64).to_le_bytes();
    for (i, &b) in time_bytes.iter().enumerate() {
        bytes[i] ^= b;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // re-set version after XOR
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // re-set variant after XOR

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

// ============ Provider tables ============

/// Map an rclone-style S3 `provider` token to our providerId.
pub(crate) fn map_s3_provider(provider: &str) -> &'static str {
    match provider.to_lowercase().as_str() {
        "aws" | "amazon" => "amazon-s3",
        "cloudflare" | "r2" => "cloudflare-r2",
        "digitalocean" | "digitaloceanspaces" => "digitalocean-spaces",
        "wasabi" => "wasabi",
        "backblaze" | "b2" => "backblaze",
        // rclone names Akamai Cloud Object Storage `Linode`.
        "linode" | "linodeobjectstorage" | "akamai" | "akamai-cloud" | "akamai-object-storage" => {
            "linode-object-storage"
        }
        "scaleway" => "scaleway",
        "stackpath" => "stackpath",
        "storj" => "storj",
        "idrive" | "idrivee2" => "idrive-e2",
        "filebase" => "filebase",
        // rclone >= 1.74.0 names Fastly Object Storage `Fastly`.
        "fastly" => "fastly",
        "minio" => "minio",
        "ceph" => "custom-s3",
        "arvancloud" => "custom-s3",
        "huaweiobs" | "obs" => "custom-s3",
        // rclone's tokens for presets AeroFTP has: the export writes
        // `Alibaba`, `TencentCOS` and `GCS`, so mapping them to custom S3 made
        // every such profile come back without its preset.
        "tencentcos" | "cos" => "tencent-cos",
        "alibaba" | "alicloud" | "oss" => "alibaba-oss",
        "gcs" => "google-cloud-storage",
        "ibmcos" | "ibm-cos" | "ibm" => "ibm-cos",
        "neon" => "neon-s3",
        "ionos" => "ionos-s3",
        "petabox" => "custom-s3",
        "seaweedfs" => "custom-s3",
        "netease" => "custom-s3",
        "qiniu" => "custom-s3",
        _ => "custom-s3",
    }
}

/// One row of `src/shared/s3-host-map.json`, the host table the frontend's
/// `deriveProviderId` reads too.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct S3HostEntry {
    provider_id: String,
    domains: Vec<String>,
    #[serde(default)]
    host_patterns: Vec<String>,
}

#[derive(serde::Deserialize)]
struct S3HostMap {
    providers: Vec<S3HostEntry>,
}

/// The shared host table with its patterns compiled once.
fn s3_host_map() -> &'static [(S3HostEntry, Vec<regex::Regex>)] {
    static MAP: std::sync::LazyLock<Vec<(S3HostEntry, Vec<regex::Regex>)>> =
        std::sync::LazyLock::new(|| {
            let map: S3HostMap =
                serde_json::from_str(include_str!("../../src/shared/s3-host-map.json"))
                    .expect("valid S3 host map");
            map.providers
                .into_iter()
                .map(|entry| {
                    let patterns = entry
                        .host_patterns
                        .iter()
                        .map(|p| regex::Regex::new(p).expect("valid S3 host pattern"))
                        .collect();
                    (entry, patterns)
                })
                .collect()
        });
    &MAP
}

/// The provider a bare, lowercase endpoint host belongs to in the shared
/// table: the host equals one of its domains or ends with `.` + domain, or
/// matches one of its host patterns. Never a substring, so a bucket named
/// after another vendor stays with the host's vendor and a lookalike matches
/// nothing (#1506 Requested 173). The trailing dot of a fully qualified name
/// is not part of the host.
pub(crate) fn s3_provider_for_host(host: &str) -> Option<&'static str> {
    let host = host.trim_end_matches('.');
    s3_host_map().iter().find_map(|(entry, patterns)| {
        let by_domain = entry.domains.iter().any(|domain| {
            host == domain
                || host
                    .strip_suffix(domain.as_str())
                    .is_some_and(|rest| rest.ends_with('.'))
        });
        (by_domain || patterns.iter().any(|p| p.is_match(host)))
            .then_some(entry.provider_id.as_str())
    })
}

/// Infer the S3 providerId from an endpoint URL or bare host. Used by every
/// importer whose source records an endpoint rather than a provider token
/// (aws, mc, s3cmd, kopia, duplicacy, restic).
pub(crate) fn map_s3_provider_from_endpoint(endpoint: &str) -> &'static str {
    let h = endpoint
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(endpoint)
        .split('/')
        .next()
        .unwrap_or(endpoint)
        .to_lowercase();
    // No endpoint is the AWS default in every source that records one.
    if h.is_empty() {
        return "amazon-s3";
    }
    let host = h.split(':').next().unwrap_or("").trim_end_matches('.');
    if let Some(provider_id) = s3_provider_for_host(host) {
        return provider_id;
    }
    // MinIO, last: a MinIO server has no fixed domain, so outside MinIO's own
    // `min.io` the only signal is a host label named `minio` (`minio`,
    // `minio2`, `s3-minio`). A whole label, not a substring: `dominion.example`
    // is not MinIO.
    let minio_label = host
        .split(['.', '-', '_'])
        .any(|label| label.trim_end_matches(|c: char| c.is_ascii_digit()) == "minio");
    if host == "min.io" || host.ends_with(".min.io") || minio_label {
        return "minio";
    }
    "custom-s3"
}

/// Map an rclone-style WebDAV `vendor` token to our providerId.
pub(crate) fn map_webdav_vendor(vendor: &str) -> &'static str {
    match vendor.to_lowercase().as_str() {
        "nextcloud" => "nextcloud",
        "owncloud" => "owncloud",
        "sharepoint" | "sharepoint-ntlm" => "custom-webdav",
        "fastmail" => "custom-webdav",
        _ => "custom-webdav",
    }
}

/// The Nextcloud-as-a-service preset a WebDAV host belongs to, on a domain
/// boundary. rclone names them all `vendor = nextcloud`, so an import reads
/// the preset back from the host: without it a Murena profile came back as
/// `nextcloud` and its drive counted twice next to the original.
pub(crate) fn nextcloud_preset_for_host(host: &str) -> Option<&'static str> {
    let authority = endpoint_host(host.trim());
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority.as_str(), |(_, host)| host);
    let host = host_port
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    HOSTED_NEXTCLOUD_DOMAINS
        .iter()
        .find(|(domain, _)| host == *domain || host.ends_with(&format!(".{domain}")))
        .map(|(_, id)| *id)
}

/// Hosted Nextcloud presets by the domain they live on. Held equal to
/// `HOSTED_NEXTCLOUD_PRESET_DOMAINS` in `src/utils/storageDedup.ts`.
pub(crate) const HOSTED_NEXTCLOUD_DOMAINS: &[(&str, &str)] = &[
    ("murena.io", "murena"),
    ("felicloud.com", "felicloud"),
    ("tab.digital", "tabdigital"),
];

/// A hosted Nextcloud preset id (`murena`, `felicloud`, `tabdigital`).
pub(crate) fn is_hosted_nextcloud_preset(provider_id: &str) -> bool {
    HOSTED_NEXTCLOUD_DOMAINS
        .iter()
        .any(|(_, id)| *id == provider_id)
}

/// The plain (non-Nextcloud) WebDAV preset a URL belongs to, on a domain
/// boundary. rclone names them all `vendor = other`, which names no preset,
/// so an import reads the preset back from the url: without it a mailru-cloud
/// profile came back as `custom-webdav` and its drive counted twice next to
/// the original. The scheme is optional and read in any case, and the host
/// must equal the preset's domain or end with `.` + it, never a substring, so
/// a lookalike (`gmail.com`, `storage-file-us.mail.com.evil.net`) names
/// nothing. Dosya serves S3 and WebDAV on one host, so its preset is named
/// only when the path starts with `/webdav` (`/s3` is the S3 endpoint).
pub(crate) fn map_webdav_provider_from_url(url: &str) -> Option<&'static str> {
    let parts = split_endpoint(url.trim())?;
    let host = parts
        .host_port
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let on_domain = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    // Same domain boundaries as `deriveProviderId` in serverListFilter.ts:
    // the two mappers must name the same preset for the same url.
    if on_domain("mail.ru") {
        return Some("mailru-cloud");
    }
    if on_domain("gmx.com") {
        return Some("gmx-webdav");
    }
    if on_domain("mail.com") {
        return Some("mailcom-webdav");
    }
    let path = parts.path.to_ascii_lowercase();
    if host == "api.dosya.dev" && (path == "/webdav" || path.starts_with("/webdav/")) {
        return Some("dosya-webdav");
    }
    None
}

// ============ URL / host helpers ============

/// The parts of an endpoint an importer may keep: scheme, `host[:port]` and
/// path. Userinfo, query and fragment are dropped.
pub(crate) struct EndpointParts<'a> {
    pub scheme: Option<&'a str>,
    pub host_port: &'a str,
    pub path: &'a str,
}

fn is_valid_tcp_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn has_non_empty_hostname(host_port: &str) -> bool {
    if host_port.is_empty() {
        return false;
    }
    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((inside, after_close)) = after_open.split_once(']') else {
            return false;
        };
        if inside.trim().is_empty() {
            return false;
        }
        return after_close.is_empty()
            || after_close.strip_prefix(':').is_some_and(is_valid_tcp_port);
    }
    if host_port.starts_with(':') {
        return false;
    }
    if let Some((host, port)) = host_port.rsplit_once(':') {
        return !host.trim().is_empty() && is_valid_tcp_port(port);
    }
    true
}

pub(crate) fn is_ipv6_host_literal(raw: &str) -> bool {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(trimmed);
    let (address, scope) = inner
        .split_once('%')
        .map_or((inner, None), |(address, scope)| (address, Some(scope)));
    !address.is_empty()
        && scope.is_none_or(|scope| {
            !scope.is_empty()
                && scope
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        })
        && address.parse::<std::net::Ipv6Addr>().is_ok()
}

pub(crate) fn split_host_port(raw: &str) -> Option<(String, Option<u16>)> {
    let trimmed = raw.trim();
    if is_ipv6_host_literal(trimmed) {
        let host = if trimmed.starts_with('[') {
            trimmed.to_string()
        } else {
            format!("[{trimmed}]")
        };
        return Some((host, None));
    }
    if let Some(after_open) = trimmed.strip_prefix('[') {
        let (inside, after_close) = after_open.split_once(']')?;
        if !is_ipv6_host_literal(inside) {
            return None;
        }
        if after_close.is_empty() {
            return Some((format!("[{inside}]"), None));
        }
        let port = after_close.strip_prefix(':')?;
        return is_valid_tcp_port(port).then(|| (format!("[{inside}]"), port.parse::<u16>().ok()));
    }
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return None;
    }
    if let Some((host, port)) = trimmed.rsplit_once(':') {
        if host.is_empty() || !is_valid_tcp_port(port) {
            return None;
        }
        return Some((host.to_string(), port.parse::<u16>().ok()));
    }
    Some((raw.to_string(), None))
}

pub(crate) fn try_hostname_field(raw: &str) -> Option<String> {
    if is_ipv6_host_literal(raw) {
        return split_host_port(raw).map(|(host, _)| host);
    }
    let parts = split_endpoint(raw)?;
    let after_scheme = raw
        .trim()
        .split_once("://")
        .map_or(raw.trim(), |(_, rest)| rest);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    if parts.path.contains('@') && !authority.contains('@') {
        return None;
    }
    Some(parts.host_port.to_string())
}

/// Split an endpoint into scheme, `host[:port]` and path, without userinfo,
/// query or fragment.
///
/// Recognizes `scheme://` only at the start of the input (RFC 3986 scheme
/// characters before any `/`, `?`, `#`, or `@`) so a `://` inside a query
/// parameter is never misread as the host. Returns `None` when the extracted
/// hostname is empty (e.g. `https:///bucket`, `https://:9000`) or when an `@`
/// after the authority is ambiguous with userinfo containing an unencoded `/`,
/// `?`, or `#`. A valid `host[:port]` authority without `@` (when a scheme is
/// present, or a bare host without `:`) still permits RFC 3986 `@` inside path
/// segments (e.g. `https://dav.example.test/users/alice@example.test/files`,
/// `https://objects.example.test:9000/team@east`).
pub(crate) fn split_endpoint(endpoint: &str) -> Option<EndpointParts<'_>> {
    let trimmed = endpoint.trim();
    let (scheme, after_scheme) = match trimmed.split_once("://") {
        Some((candidate, rest))
            if !candidate.is_empty()
                && candidate.as_bytes()[0].is_ascii_alphabetic()
                && candidate
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) =>
        {
            (Some(candidate), rest)
        }
        _ => (None, trimmed),
    };
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let (authority, rest) = after_scheme.split_at(authority_end);
    if authority_has_backslash(authority) {
        return None;
    }
    let (path, tail) = match rest.find(['?', '#']) {
        Some(idx) => rest.split_at(idx),
        None => (rest, ""),
    };
    if tail.contains('@')
        || (path.contains('@')
            && (authority.contains('@')
                || (authority.contains(':')
                    && (scheme.is_none() || !has_non_empty_hostname(authority)))))
    {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority)
        .trim();
    if !has_non_empty_hostname(host_port) {
        return None;
    }
    Some(EndpointParts {
        scheme,
        host_port,
        path,
    })
}

/// The authority of `endpoint` (after an optional `scheme://`, up to the
/// path, query or fragment) holds a backslash. A URL parser ends the
/// authority there (`https://a.example\@b.example/` reaches `a.example`),
/// while a split at `/` reads `b.example`, so such an endpoint is refused
/// rather than read as a server it does not name.
pub(crate) fn authority_has_backslash(endpoint: &str) -> bool {
    let after_scheme = match endpoint.find("://") {
        Some(i) if !endpoint[..i].contains(['/', '?', '#']) => &endpoint[i + 3..],
        _ => endpoint,
    };
    let end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    after_scheme[..end].contains('\\')
}

/// Safe display label derived from a host/URL field when a profile or bookmark
/// has no explicit name. Strips scheme, userinfo, path, query, and fragment,
/// returning `fallback` if the host is empty or ambiguous.
pub(crate) fn safe_host_label(raw: &str, fallback: &str) -> String {
    try_hostname_field(raw)
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

fn token_may_carry_connection_string_secrets(tok: &str) -> bool {
    tok.split_once(',')
        .map(|(_, parameters)| (',', parameters))
        .or_else(|| tok.split_once(';').map(|(_, parameters)| (';', parameters)))
        .is_some_and(|(delimiter, parameters)| {
            parameters.split(delimiter).any(|parameter| {
                parameter
                    .split_once('=')
                    .is_some_and(|(key, _)| !key.trim().is_empty())
            })
        })
}

fn token_may_carry_url_secrets(tok: &str) -> bool {
    if tok.contains("://") {
        return true;
    }
    if let Some((before_at, _)) = tok.rsplit_once('@') {
        if before_at.contains(':') {
            return true;
        }
    }
    if let Some((_, query)) = tok.split_once('?') {
        if query.contains('=') || query.contains("://") {
            return true;
        }
    }
    false
}

/// Sanitize a site/session/remote name before placing it in a serialized
/// profile, `*ImportWarning` or skip entry. Ordinary human names (e.g.
/// `"Production"`, `"My NAS"`, `"Ops (alice@corp.example)"`,
/// `"s3cmd s3.example.com:9000"`) are preserved unchanged. Single-token
/// URL/credential/query names strip userinfo and query parameters via
/// [`safe_host_label`]. Connection-string labels and names containing
/// whitespace together with secret markers are replaced as a whole with
/// `fallback`, so no parameter value or trailing password fragment survives.
pub(crate) fn sanitize_warning_name(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let may_carry_secrets = |token: &str| {
        token_may_carry_url_secrets(token) || token_may_carry_connection_string_secrets(token)
    };
    if !trimmed.contains(char::is_whitespace) {
        if token_may_carry_connection_string_secrets(trimmed) {
            return fallback.to_string();
        }
        if token_may_carry_url_secrets(trimmed) || trimmed.contains('?') || trimmed.contains('#') {
            return safe_host_label(trimmed, fallback);
        }
        return trimmed.to_string();
    }
    if may_carry_secrets(trimmed) || trimmed.split_whitespace().any(may_carry_secrets) {
        return fallback.to_string();
    }
    trimmed.to_string()
}

/// `host[:port]` of an endpoint, without scheme, userinfo, path, query or
/// fragment; `None` as for [`split_endpoint`].
pub(crate) fn try_endpoint_host(endpoint: &str) -> Option<String> {
    split_endpoint(endpoint).map(|parts| parts.host_port.to_string())
}

/// Strip scheme, userinfo, path, query, and fragment from an endpoint, keeping
/// `host[:port]`. Returns an empty string when [`try_endpoint_host`] refuses
/// an ambiguous `@` after the authority.
pub(crate) fn endpoint_host(endpoint: &str) -> String {
    try_endpoint_host(endpoint).unwrap_or_default()
}

/// An endpoint as a profile may store it, with its optional scheme and path
/// but without userinfo, query or fragment. `None` as for [`split_endpoint`].
pub(crate) fn endpoint_without_secrets(endpoint: &str) -> Option<String> {
    let parts = split_endpoint(endpoint)?;
    Some(match parts.scheme {
        Some(scheme) => format!("{scheme}://{}{}", parts.host_port, parts.path),
        None => format!("{}{}", parts.host_port, parts.path),
    })
}

/// An endpoint URL as a profile may store it: `scheme://host[:port]/path`,
/// without userinfo, query or fragment. `None` without a scheme, or as for
/// [`split_endpoint`].
pub(crate) fn endpoint_url_without_secrets(endpoint: &str) -> Option<String> {
    let parts = split_endpoint(endpoint)?;
    let scheme = parts.scheme?;
    Some(format!("{scheme}://{}{}", parts.host_port, parts.path))
}

/// Default TCP port for a protocol token.
pub(crate) fn default_port_for(protocol: &str) -> u32 {
    match protocol {
        "ftp" => 21,
        "ftps" => 990,
        "sftp" | "scp" => 22,
        // s3 / webdav / https endpoints all default to TLS 443
        _ => 443,
    }
}

// ============ serde_json helpers ============

/// Build a serde_json object from `(key, Option<String>)` pairs, skipping
/// `None` and empty values so optional metadata never produces noise keys.
pub(crate) fn json_map(
    pairs: &[(&str, Option<String>)],
) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    for (k, v) in pairs {
        if let Some(val) = v {
            if !val.is_empty() {
                m.insert((*k).to_string(), serde_json::Value::String(val.clone()));
            }
        }
    }
    m
}

// ============ Atomic secret-bearing write ============

/// Writes an export's file through [`atomic_write_600`], unless the export
/// wrote no profile: then the destination is left as it was. A file holding
/// only the format's header would replace one the user may already have (a
/// `WinSCP.ini`, an `~/.ssh/config` with hosts of its own), for an export
/// that reports nothing exported. Every bridge exporter writes its file
/// through here; Cyberduck, which writes one file per bookmark, creates its
/// folder only when it writes the first one.
pub(crate) fn write_export(exported: usize, path: &Path, bytes: &[u8]) -> Result<(), String> {
    if exported == 0 {
        return Ok(());
    }
    atomic_write_600(path, bytes)
}

#[cfg(unix)]
fn fsync_parent_dir(file_path: &Path) {
    let parent = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn fsync_parent_dir(_file_path: &Path) {}

/// Stage an export payload in a `0600` O_EXCL temp file inside `parent` and
/// flush it to disk before any destination path is touched. Setting the mode
/// on the open file handle before rename avoids a post-rename `chmod(path)`
/// that could follow a link swapped in after `persist`.
pub(crate) fn stage_export_temp_600(
    parent: &Path,
    bytes: &[u8],
) -> std::io::Result<tempfile::NamedTempFile> {
    stage_export_temp_600_with_acl(parent, bytes, crate::windows_acl::restrict_to_owner_checked)
}

fn stage_export_temp_600_with_acl(
    parent: &Path,
    bytes: &[u8],
    restrict_acl: impl FnOnce(&std::fs::File, &Path) -> std::io::Result<()>,
) -> std::io::Result<tempfile::NamedTempFile> {
    use std::io::Write;
    #[cfg(windows)]
    let mut tmp = {
        use crate::windows_acl::{FILE_SHARE_DELETE, STAGING_ACCESS};
        use std::os::windows::fs::OpenOptionsExt;
        tempfile::Builder::new()
            .prefix(".aeroftp-bridge-export-")
            .make_in(parent, |path| {
                std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .access_mode(STAGING_ACCESS)
                    .share_mode(FILE_SHARE_DELETE)
                    .open(path)
            })?
    };
    #[cfg(not(windows))]
    let mut tmp = tempfile::Builder::new()
        .prefix(".aeroftp-bridge-export-")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    // On Windows, `tempfile` inherits the parent directory's DACL; restrict
    // access to the current user (+ SYSTEM/Administrators) BEFORE writing any
    // secret bytes, failing closed if owner-only restriction fails. The ACL
    // call gets the open handle, so a path rename under FILE_SHARE_DELETE
    // cannot redirect the hardening onto a different file object.
    restrict_acl(tmp.as_file(), tmp.path())?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

/// Rename a pre-staged `0600` temp file into `path` and fsync the parent
/// directory. On Windows the rename goes through the OPEN HANDLE
/// (`SetFileInformationByHandle`), so publication is bound to the file object
/// that received the bytes: a path swapped under `FILE_SHARE_DELETE` in the
/// meantime cannot publish a different file.
pub(crate) fn persist_staged_temp(
    tmp: tempfile::NamedTempFile,
    path: &Path,
) -> Result<(), tempfile::PersistError> {
    persist_staged_temp_impl(tmp, path, true)
}

/// Rename a pre-staged `0600` temp file into `path` without replacing an
/// existing entry, then fsync the parent directory (handle-based on Windows,
/// see [`persist_staged_temp`]).
pub(crate) fn persist_staged_temp_noclobber(
    tmp: tempfile::NamedTempFile,
    path: &Path,
) -> Result<(), tempfile::PersistError> {
    persist_staged_temp_impl(tmp, path, false)
}

fn persist_staged_temp_impl(
    // `mut` is only needed on Windows (disable_cleanup takes &mut self); on
    // other targets the value is consumed by persist*.
    #[cfg_attr(not(windows), allow(unused_mut))] mut tmp: tempfile::NamedTempFile,
    path: &Path,
    replace: bool,
) -> Result<(), tempfile::PersistError> {
    #[cfg(windows)]
    {
        if let Err(error) = rename_staged_by_handle(tmp.as_file(), path, replace) {
            return Err(tempfile::PersistError { error, file: tmp });
        }
        // The file object now sits at `path`; disarm the temp file's drop
        // cleanup without touching the old staging path (keep() would rename
        // or remove whatever sits at that path now).
        tmp.disable_cleanup(true);
        fsync_parent_dir(path);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if replace {
            tmp.persist(path)?;
        } else {
            tmp.persist_noclobber(path)?;
        }
        fsync_parent_dir(path);
        Ok(())
    }
}

/// Rename the file behind `file`'s open handle to `dest` with
/// `SetFileInformationByHandle(FileRenameInfo)`: handle-based, so the
/// publication targets the staged file object itself, never whatever a
/// renamed path points at now.
#[cfg(windows)]
fn rename_staged_by_handle(
    file: &std::fs::File,
    dest: &Path,
    replace: bool,
) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{FileRenameInfo, SetFileInformationByHandle};
    let wide: Vec<u16> = dest
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let (buf, size) = rename_info_buffer(&wide, replace);
    // SAFETY: buf holds a complete FILE_RENAME_INFO of size bytes (see rename_info_buffer); file is the caller's open staged File, borrowed only for the call.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileRenameInfo,
            buf.as_ptr() as *const core::ffi::c_void,
            size as u32,
        )
        .map_err(|e| {
            // Preserve the native error kind (e.g. AlreadyExists for a
            // noclobber rename onto an occupied destination) so callers can
            // retry the next side slot; fall back to Other only when the
            // windows error carries no Win32 code.
            windows::Win32::Foundation::WIN32_ERROR::from_error(&e)
                .map(|w| std::io::Error::from_raw_os_error(w.0 as i32))
                .unwrap_or_else(|| {
                    std::io::Error::other(format!(
                        "SetFileInformationByHandle(FileRenameInfo): {e}"
                    ))
                })
        })?;
    }
    Ok(())
}

/// A `FILE_RENAME_INFO` for `wide` (the NUL-terminated destination path) and
/// its size in bytes. `FileName` is a trailing array, so the struct is built
/// in a buffer longer than itself; the buffer is `u64`-backed so the struct is
/// 8-aligned (a `u8` buffer is only 1-aligned and every field write would be
/// unaligned).
#[cfg(windows)]
fn rename_info_buffer(wide: &[u16], replace: bool) -> (Vec<u64>, usize) {
    use windows::Win32::Foundation::{BOOLEAN, HANDLE};
    use windows::Win32::Storage::FileSystem::FILE_RENAME_INFO;
    // The struct's own FileName: [u16; 1] holds the first element.
    let size = std::mem::size_of::<FILE_RENAME_INFO>() + (wide.len() - 1) * 2;
    let mut buf = vec![0u64; size.div_ceil(8)];
    // SAFETY: buf is 8-aligned and holds at least size bytes, the struct plus its trailing FileName array, so every write below, including copying all of wide into FileName, stays inside it.
    unsafe {
        let info = buf.as_mut_ptr() as *mut FILE_RENAME_INFO;
        (*info).Anonymous.ReplaceIfExists = BOOLEAN(if replace { 1 } else { 0 });
        (*info).RootDirectory = HANDLE(core::ptr::null_mut());
        (*info).FileNameLength = ((wide.len() - 1) * 2) as u32;
        // Through the raw place, not a reference to the one-element array, so
        // the pointer may cover the whole trailing name.
        let name = std::ptr::addr_of_mut!((*info).FileName).cast::<u16>();
        std::ptr::copy_nonoverlapping(wide.as_ptr(), name, wide.len());
    }
    (buf, size)
}

#[cfg(all(test, windows))]
mod rename_info_tests {
    use super::rename_info_buffer;
    use windows::Win32::Storage::FileSystem::FILE_RENAME_INFO;

    #[test]
    fn the_rename_info_is_aligned_sized_and_carries_the_whole_name() {
        let wide: Vec<u16> = "C:\\staging\\a much longer destination name.bin"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let (buf, size) = rename_info_buffer(&wide, true);
        let info = buf.as_ptr() as *const FILE_RENAME_INFO;
        assert_eq!(
            info as usize % std::mem::align_of::<FILE_RENAME_INFO>(),
            0,
            "the struct must sit at its natural alignment"
        );
        assert!(
            buf.len() * 8 >= size,
            "the buffer holds the size passed to Windows"
        );
        // SAFETY: info points at the FILE_RENAME_INFO rename_info_buffer built in buf, which is alive and holds size bytes, FileName array included.
        unsafe {
            assert_eq!((*info).FileNameLength as usize, (wide.len() - 1) * 2);
            assert_eq!((*info).Anonymous.ReplaceIfExists.0, 1);
            let name = std::slice::from_raw_parts(
                std::ptr::addr_of!((*info).FileName).cast::<u16>(),
                wide.len(),
            );
            assert_eq!(name, &wide[..]);
        }
        let (keep_buf, _) = rename_info_buffer(&wide, false);
        let keep = keep_buf.as_ptr() as *const FILE_RENAME_INFO;
        // SAFETY: as above, for the buffer built with replace = false, alive in keep_buf until the end of the test.
        assert_eq!(unsafe { (*keep).Anonymous.ReplaceIfExists.0 }, 0);
    }
}

/// Atomic write (temp + rename) with `0600` on unix. Mandatory for any
/// exported file that carries a secret (restic env script, duplicacy
/// preferences, kopia storage block, aws/mc/s3cmd native files).
///
/// The secret goes through an O_EXCL tempfile whose mode is set to `0600` on
/// the handle and `sync_all`'d before rename, then the parent directory is
/// fsynced. This closes two hazards the old predictable `<name>.aerotmp` +
/// `std::fs::write` had: (1) the temp was created at the process umask
/// (world/group-readable) and only chmod'd to `0600` *after* the plaintext
/// credentials were already on disk, leaving a readable window on the secret;
/// and (2) the predictable path let another local user pre-plant a symlink
/// there and redirect the plaintext write.
/// Mirrors `keystore_export::atomic_write_synced`. CLAUDE-AV-B9-03
pub(crate) fn atomic_write_600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    atomic_write_600_with_post_persist(path, bytes, || {})
}

fn atomic_write_600_with_post_persist(
    path: &Path,
    bytes: &[u8],
    after_persist: impl FnOnce(),
) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = stage_export_temp_600(parent, bytes).map_err(|e| format!("write temp: {e}"))?;
    // `persist` renames the synced 0600 temp onto the target; on failure the
    // returned `PersistError` owns the tempfile, so dropping it unlinks it.
    persist_staged_temp(tmp, path).map_err(|e| format!("rename into place: {e}"))?;
    after_persist();
    Ok(())
}

/// Atomic `0600` write that never replaces an existing destination. Used for
/// generated side files where a probe-to-rename race must not overwrite another
/// writer's file. `AlreadyExists` is returned unchanged so the caller can retry
/// a different name.
#[cfg(test)]
pub(crate) fn atomic_write_600_noclobber(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = stage_export_temp_600(parent, bytes)?;
    persist_staged_temp_noclobber(tmp, path).map_err(|e| e.error)?;
    Ok(())
}

/// Maximum accepted size for an imported foreign config file. The GUI import
/// command (`bridge_commands.rs`) already rejects anything larger; this mirrors
/// the cap for the CLI import paths, whose importers `read_to_string` the whole
/// file into memory. CLAUDE-AV-B9-02
pub const MAX_IMPORT_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Reject an oversized import config before an importer reads it into memory,
/// matching the GUI's 10 MB guard. A file whose metadata can't be read (e.g.
/// it doesn't exist) is passed through so the importer's own not-found handling
/// still runs. CLAUDE-AV-B9-02
pub fn ensure_import_file_size_ok(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(m) if m.len() > MAX_IMPORT_FILE_BYTES => Err("File too large (max 10 MB)".to_string()),
        _ => Ok(()),
    }
}

/// Open `path` for reading only if it is a regular file, without blocking on a
/// FIFO. A FIFO blocks `open(2)` until a writer appears, before any check on
/// the opened handle could refuse it; `O_NONBLOCK` makes the open return at
/// once and does not change reads from a regular file.
pub(crate) fn open_regular_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Read at most `max_bytes` UTF-8 bytes from `reader`, refusing oversized input
/// without reading past `max_bytes + 1` bytes.
pub(crate) fn read_bounded_utf8<R: std::io::Read>(
    reader: R,
    max_bytes: u64,
) -> Result<String, String> {
    use std::io::Read;

    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "File too large (max {} MB)",
            max_bytes.div_ceil(1024 * 1024)
        ));
    }
    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8: {e}"))
}

/// Read a regular UTF-8 import file through one handle, enforcing `max_bytes`
/// on the open handle and during the read so a file that grows or is swapped
/// after opening cannot bypass the cap, and a FIFO fails without blocking.
pub(crate) fn read_bounded_utf8_file(path: &Path, max_bytes: u64) -> Result<String, String> {
    let file = open_regular_file(path).map_err(|e| format!("open: {e}"))?;
    let metadata = file.metadata().map_err(|e| format!("metadata: {e}"))?;
    if metadata.len() > max_bytes {
        return Err(format!(
            "File too large (max {} MB)",
            max_bytes.div_ceil(1024 * 1024)
        ));
    }
    read_bounded_utf8(file, max_bytes)
}

/// Like [`read_bounded_utf8_file`], returning `Ok(None)` when `path` does not
/// exist while still refusing FIFOs, non-regular files, and oversized files.
pub(crate) fn read_optional_bounded_utf8_file(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<String>, String> {
    let file = match open_regular_file(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open: {e}")),
    };
    let metadata = file.metadata().map_err(|e| format!("metadata: {e}"))?;
    if metadata.len() > max_bytes {
        return Err(format!(
            "File too large (max {} MB)",
            max_bytes.div_ceil(1024 * 1024)
        ));
    }
    read_bounded_utf8(file, max_bytes).map(Some)
}

// ============ INI parser (aws, s3cmd, ...) ============

/// Maximum number of sections an imported INI may yield.
///
/// Same cap and same reason as the per-format importers: within the 10 MB file
/// limit a config can still declare hundreds of thousands of profiles, and each
/// one that carries a credential costs a full vault read-modify-write.
const MAX_IMPORT_SECTIONS: usize = 10_000;

/// Section-keyed INI parser. Mirrors the exact shape of
/// `rclone_import::parse_rclone_conf`: `[section]` headers, `key = value`
/// pairs, `#`/`;` comments, keys lowercased. An `[profile foo]` header
/// (AWS config style) collapses to `foo` so `~/.aws/config` augments
/// `~/.aws/credentials` cleanly.
pub(crate) fn parse_ini_sections(content: &str) -> HashMap<String, HashMap<String, String>> {
    let mut out: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut cur: Option<String> = None;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let raw = line[1..line.len() - 1].trim();
            let name = raw
                .strip_prefix("profile ")
                .unwrap_or(raw)
                .trim()
                .to_string();
            if !name.is_empty() {
                if !out.contains_key(&name) && out.len() >= MAX_IMPORT_SECTIONS {
                    log::warn!("ini import: stopped at the {MAX_IMPORT_SECTIONS}-section cap");
                    break;
                }
                out.entry(name.clone()).or_default();
                cur = Some(name);
            }
            continue;
        }
        if let (Some(sec), Some((k, v))) = (cur.as_ref(), line.split_once('=')) {
            if let Some(s) = out.get_mut(sec) {
                s.insert(k.trim().to_lowercase(), v.trim().to_string());
            }
        }
    }
    out
}

// ============ XML scanner (cyberduck .duck, dreamweaver .ste) ============

/// Longest entity body we accept, `&` and `;` excluded.
///
/// The longest thing that can decode is a numeric character reference
/// (`#x10FFFF` / `#1114111`, 8 characters); named entities top out at 4
/// (`apos`). Bounding the lookahead keeps `html_unescape` linear: searching the
/// whole remainder for `;` on every `&` made a field of N ampersands with no
/// semicolon cost O(N^2), and a 10 MB `.duck`/`.ste` value could hold ten
/// million of them.
const MAX_ENTITY_BODY: usize = 8;

/// Decode the small set of XML/HTML entities these config files use.
pub(crate) fn html_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        let rest = &s[i..];
        // `;` is ASCII, so a byte search cannot land inside a multi-byte
        // character and every index it yields is a valid char boundary.
        let window = rest.len().min(MAX_ENTITY_BODY + 2);
        let Some(semi) = rest.as_bytes()[..window].iter().position(|b| *b == b';') else {
            out.push(c);
            continue;
        };
        let ent = &rest[1..semi];
        let decoded = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                for _ in 0..semi {
                    chars.next();
                }
            }
            None => out.push(c),
        }
    }
    out
}

/// Extract the value of an Apple-plist style `<key>NAME</key><…>VALUE</…>`
/// pair (Cyberduck `.duck`). Accepts `<string>`, `<integer>`, and the bare
/// `<true/>`/`<false/>` booleans.
pub(crate) fn plist_field(xml: &str, key: &str) -> Option<String> {
    let kt = format!("<key>{key}</key>");
    let i = xml.find(&kt)? + kt.len();
    let rest = xml[i..].trim_start();
    if rest.starts_with("<true/>") {
        return Some("true".to_string());
    }
    if rest.starts_with("<false/>") {
        return Some("false".to_string());
    }
    for tag in ["string", "integer", "real"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        if let Some(s) = rest.strip_prefix(&open) {
            let e = s.find(&close)?;
            // A string is read as written: a plist keeps the spaces at its
            // ends, and a user name or a folder that has one is another
            // account or another folder (trimmed, `alice ` came back as
            // `alice`). A number has none to keep.
            let value = if tag == "string" {
                &s[..e]
            } else {
                s[..e].trim()
            };
            return Some(html_unescape(value));
        }
    }
    None
}

/// All substrings `<tag ...>...</tag>` (or self-closing `<tag .../>`).
pub(crate) fn split_tags(xml: &str, tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut hay = xml;
    while let Some(start) = hay.find(&open) {
        let after = &hay[start..];
        // self-closing within the opening tag
        if let Some(gt) = after.find('>') {
            if after.as_bytes().get(gt.wrapping_sub(1)) == Some(&b'/') {
                out.push(after[..=gt].to_string());
                hay = &after[gt + 1..];
                continue;
            }
        }
        if let Some(end) = after.find(&close) {
            out.push(after[..end + close.len()].to_string());
            hay = &after[end + close.len()..];
        } else {
            break;
        }
    }
    out
}

/// First `<tag ...>` element slice (opening tag through its `>` or, if a
/// matching close exists, through `</tag>`).
pub(crate) fn first_tag(xml: &str, tag: &str) -> Option<String> {
    split_tags(xml, tag).into_iter().next()
}

/// Read an attribute value from a tag slice: `attr="VALUE"` or `attr='VALUE'`.
pub(crate) fn xml_attr(tag: &str, attr: &str) -> Option<String> {
    // Match the attribute name as a token (preceded by whitespace or '<tag')
    // so `host=` does not also match `vhost=`.
    let bytes = tag.as_bytes();
    let needle = format!("{attr}=");
    let mut search_from = 0;
    while let Some(rel) = tag[search_from..].find(&needle) {
        let pos = search_from + rel;
        let ok_boundary = pos == 0 || matches!(bytes[pos - 1], b' ' | b'\t' | b'\n' | b'\r' | b'<');
        if !ok_boundary {
            search_from = pos + needle.len();
            continue;
        }
        let i = pos + needle.len();
        let q = *bytes.get(i)?;
        if q != b'"' && q != b'\'' {
            return None;
        }
        let rest = &tag[i + 1..];
        let end = rest.find(q as char)?;
        return Some(html_unescape(&rest[..end]));
    }
    None
}

// ============ Bridge source metadata (single source of truth) ============
//
// These tables describe the 12 generically-dispatched bridge sources
// (the three legacy importers rclone/winscp/filezilla keep their own
// dedicated Tauri commands and are intentionally not listed here).
// Both the CLI (`cmd_export_bridge`) and the GUI Tauri commands
// (`bridge_commands`) read from here so the protocol filter and the
// export file format never drift between the two surfaces.

/// Canonical id list for the generically-dispatched sources.
pub const BRIDGE_GENERIC_SOURCES: &[&str] = &[
    // The three original sources, migrated from their dedicated dialog modes
    // and `*_config` Tauri commands onto the generic bridge dispatcher.
    "rclone",
    "winscp",
    "filezilla",
    "aws",
    "ssh",
    "mc",
    "cyberduck",
    "s3cmd",
    "lftp",
    "putty",
    "mobaxterm",
    "dreamweaver",
    "kopia",
    "duplicacy",
    "restic",
];

/// Protocol families a given source can carry. An empty slice means the
/// source is unknown to the generic bridge (legacy/own-command sources
/// return empty here so the CLI keeps its prior `_ => &[]` behaviour).
pub fn bridge_supported_protocols(src: &str) -> &'static [&'static str] {
    match src {
        "aws" | "mc" => &["s3"],
        "s3cmd" | "kopia" | "duplicacy" | "restic" => &["s3", "sftp", "webdav"],
        "lftp" => &["ftp", "ftps", "sftp", "webdav"],
        "ssh" | "putty" => &["sftp"],
        "cyberduck" => &["ftp", "ftps", "sftp", "webdav", "s3"],
        // What the writers actually emit: MobaXterm bookmarks here are SSH /
        // FTP sessions only, and a Dreamweaver site has no S3 access type.
        // A protocol listed here that the writer then drops would vanish
        // from the export without a skipped entry.
        "mobaxterm" => &["ftp", "ftps", "sftp"],
        "dreamweaver" => &["ftp", "ftps", "sftp", "webdav"],
        // Legacy sources, now generic. Protocol sets mirror what the
        // respective `export_*` writers in `rclone_import`/`winscp_import`/
        // `filezilla_import` actually emit (anything else is skipped on export).
        // rclone round-trips every provider whose secret AeroFTP actually holds
        // and whose rclone backend takes that same secret directly: the cloud
        // accounts authenticated by a stored password / access key (Filen, MEGA,
        // Internxt, Azure, Swift, Koofr, OpenDrive, Backblaze B2) on top of the standard
        // ftp/sftp/s3/webdav set (issue #128). #128-D adds the OAuth-token
        // providers (Drive/Dropbox/OneDrive/Box/pCloud/Yandex/Zoho): their
        // export arms now emit the rclone `token` blob plus the BYO
        // client_id/secret that minted it, so rclone can refresh and the
        // remote is usable. Zoho also carries `region` and `root_folder_id`.
        // Drime, Cloudinary and ImageKit export the API keys AeroFTP signs
        // with (ImageKit only when the profile also holds the public key rclone
        // requires). kDrive exports its static API token as rclone's `token`
        // blob with `drive_id` and `root_folder_id = 1`; a profile without a
        // numeric drive ID or a usable static token is skipped by the exporter
        // with the reason. Proton Drive exports the native client's session as
        // rclone's cached login (`client_*`); a CLI profile or one not signed
        // in is skipped by the exporter with the reason. FileLu has an rclone
        // backend that needs a secret the vault does not hold:
        // `bridge_export_refusal` says which.
        // Jottacloud is intentionally NOT here: it exports via a dedicated path
        // that rebuilds its persisted OIDC refresh token into a working rclone
        // token, which only the CLI (`cmd_export_rclone`/`collect_export_scaffold`)
        // implements. The GUI bridge export has no refresh-blob injection, so it
        // gates Jottacloud rather than emit a broken remote (see `cmd_export_rclone`).
        "rclone" => &[
            "ftp",
            "ftps",
            "sftp",
            "webdav",
            "s3",
            "filen",
            "mega",
            "internxt",
            "azure",
            "swift",
            "koofr",
            "opendrive",
            "backblaze",
            "googledrive",
            "dropbox",
            "onedrive",
            "box",
            "pcloud",
            "yandexdisk",
            "zohoworkdrive",
            "drime",
            "kdrive",
            "cloudinary",
            "imagekit",
            "proton",
            "dosya",
        ],
        "winscp" => &["ftp", "ftps", "sftp", "webdav", "s3"],
        "filezilla" => &["ftp", "ftps", "sftp", "s3"],
        _ => &[],
    }
}

/// Profiles `src` cannot carry although the target tool has a backend for
/// their provider, each with the reason (a secret the AeroFTP vault does not
/// hold, or a step only the CLI does). The generic "not exportable" would read
/// as "the tool cannot reach this provider". Read by the CLI's skipped list and
/// by the GUI Export, which shows the reason next to the profile it greys out.
pub fn bridge_export_refusals(src: &str) -> &'static [(&'static str, &'static str)] {
    match src {
        // Measured on a live account: rclone v1.75.1 answers "Invalid FileLu
        // Rclone Key" to the API key AeroFTP holds, since its backend calls
        // filelu.com/rclone, not the filelu.com/api that key is for.
        "rclone" => &[
            (
                "filelu",
                "rclone's filelu backend signs in with the FileLu Rclone key (RC_..., \
                 shown in My Account once Rclone is switched on), a different key from \
                 the API key AeroFTP uses. Create the remote with `rclone config` and \
                 that key.",
            ),
            // The CLI adds Jottacloud to its own list (`cmd_export_rclone`), so
            // this reason is only ever shown by the GUI.
            (
                "jottacloud",
                "the GUI export cannot rebuild Jottacloud's login token for rclone; \
                 `aeroftp-cli export rclone` can.",
            ),
        ],
        _ => &[],
    }
}

/// The reason [`bridge_export_refusals`] gives for `protocol`, if any. `None`
/// leaves the caller's generic reason.
pub fn bridge_export_refusal(src: &str, protocol: &str) -> Option<&'static str> {
    bridge_export_refusals(src)
        .iter()
        .find(|(refused, _)| *refused == protocol)
        .map(|(_, reason)| *reason)
}

/// `(extension, human label)` for the file an export writes. `None` for
/// sources outside the generic bridge.
pub fn bridge_export_format(src: &str) -> Option<(&'static str, &'static str)> {
    let pair = match src {
        "aws" => ("ini", "AWS credentials"),
        "ssh" => ("conf", "ssh_config"),
        "mc" => ("json", "mc config.json"),
        "cyberduck" => ("duck", "Cyberduck bookmarks"),
        "s3cmd" => ("cfg", ".s3cfg"),
        "lftp" => ("rc", "lftp rc"),
        "putty" => ("reg", "PuTTY sessions"),
        "mobaxterm" => ("ini", "MobaXterm.ini"),
        "dreamweaver" => ("ste", "Dreamweaver site"),
        "kopia" => ("conf", "kopia repository config"),
        "duplicacy" => ("json", "duplicacy preferences"),
        "restic" => ("sh", "restic env script"),
        "rclone" => ("conf", "rclone.conf"),
        "winscp" => ("ini", "WinSCP.ini"),
        "filezilla" => ("xml", "FileZilla sitemanager"),
        _ => return None,
    };
    Some(pair)
}

/// File-picker hint for an import: `(filter name, accepted extensions)`.
/// Many of these configs are conventionally extensionless (`credentials`,
/// `config`, `.s3cfg`), so the extension list is a UX convenience only:
/// the server side validates by canonicalisation/size, not by extension.
pub fn bridge_import_filter(src: &str) -> (&'static str, &'static [&'static str]) {
    match src {
        "aws" => ("AWS credentials", &["ini", "conf", "txt"]),
        "ssh" => ("ssh config", &["conf", "config", "txt"]),
        "mc" => ("mc config", &["json"]),
        "cyberduck" => ("Cyberduck bookmark", &["duck", "plist", "xml"]),
        "s3cmd" => ("s3cmd config", &["cfg", "s3cfg", "ini", "conf"]),
        "lftp" => ("lftp rc", &["rc", "conf", "txt"]),
        "putty" => ("PuTTY registry export", &["reg"]),
        "mobaxterm" => ("MobaXterm config", &["ini"]),
        "dreamweaver" => ("Dreamweaver site export", &["ste"]),
        "kopia" => ("kopia repository config", &["config", "conf", "json"]),
        "duplicacy" => ("duplicacy preferences", &["json", "txt"]),
        "restic" => ("restic env script", &["sh", "env", "txt"]),
        "rclone" => ("rclone config", &["conf", "cfg"]),
        "winscp" => ("WinSCP config", &["ini"]),
        "filezilla" => ("FileZilla config", &["xml"]),
        _ => ("Configuration", &["*"]),
    }
}

/// How much of a usable secret an import can realistically recover.
/// `"full"`: plaintext/obfuscated secret present, upgraded into the
/// vault. `"limited"`: only part of the secret material (host-bound or
/// optional). `"metadata"`: connection metadata only (secret lives in an
/// OS keychain / SSH agent / interactive prompt).
pub fn bridge_secret_policy(src: &str) -> &'static str {
    match src {
        "aws" | "mc" | "s3cmd" | "dreamweaver" | "kopia" | "restic" => "full",
        // rclone obscure + WinSCP/FileZilla obfuscated secrets are recovered
        // and re-encrypted into the AES-256-GCM vault (a security upgrade).
        "rclone" | "winscp" | "filezilla" => "full",
        "lftp" | "mobaxterm" | "duplicacy" => "limited",
        "ssh" | "cyberduck" | "putty" => "metadata",
        _ => "metadata",
    }
}

// ============ Export endpoints ============

/// The server a saved profile points at, split into the parts foreign
/// config formats ask for.
///
/// Every exporter used to rebuild the address from `host` + `port` on its
/// own, assuming `host` is a bare host name. It is not: a WebDAV or
/// Cloudflare R2 profile stores a full URL there (`https://dav.example.com/`),
/// and a MinIO profile stores nothing there at all, keeping its endpoint in
/// `options.endpoint`. The results were `https://https://...` URLs, WebDAV
/// URLs nested inside other URLs, and S3 bookmarks with no endpoint, which
/// point at AWS. [`resolve_export_endpoint`] reads the address through the
/// builders the connection itself uses (`WebDavConfig`, `S3Config`), so an
/// export can only point at the server AeroFTP connects to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportEndpoint {
    /// `"https"` or `"http"`.
    pub scheme: &'static str,
    /// Host name or IP literal (IPv6 keeps its brackets), no port, no path.
    pub host: String,
    /// Only when it differs from the scheme's default port.
    pub port: Option<u16>,
    /// `""` or `"/a/b"`, never a trailing slash.
    pub path: String,
    /// S3 only: the connection addresses buckets path-style.
    pub s3_path_style: bool,
}

impl ExportEndpoint {
    pub fn is_tls(&self) -> bool {
        self.scheme == "https"
    }

    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or(if self.is_tls() { 443 } else { 80 })
    }

    /// `host[:port]`, the port only when it is not the scheme default.
    pub fn authority(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{}", self.host, p),
            None => self.host.clone(),
        }
    }

    /// `scheme://host[:port]`, no path.
    pub fn base_url(&self) -> String {
        format!("{}://{}", self.scheme, self.authority())
    }

    /// `scheme://host[:port]/path`, no trailing slash.
    pub fn url(&self) -> String {
        format!("{}{}", self.base_url(), self.path)
    }
}

fn split_endpoint_url(raw: &str, s3_path_style: bool) -> Result<ExportEndpoint, String> {
    // The reason reaches the export report (CLI, GUI). An address can carry a
    // user and a password (`https://key:secret@host`), so it is never quoted.
    let url = url::Url::parse(raw.trim())
        .map_err(|e| format!("its endpoint is not a valid URL ({e})"))?;
    let scheme = match url.scheme() {
        "https" => "https",
        "http" => "http",
        other => {
            return Err(format!(
                "its endpoint uses the unsupported scheme {other:?}"
            ))
        }
    };
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "its endpoint has no host".to_string())?
        .to_string();
    // `Url::port` is already `None` for the scheme's default port.
    let port = url.port();
    let path = url.path().trim_end_matches('/').to_string();
    Ok(ExportEndpoint {
        scheme,
        host,
        port,
        path,
        s3_path_style,
    })
}

/// Whether a profile is native B2: imported from another tool, it is stored as
/// S3 with the `backblaze-b2` preset and no server. The formats with a B2 form
/// of their own write that, and need no S3 endpoint for it.
pub fn is_native_b2(protocol: &str, provider_id: Option<&str>) -> bool {
    protocol == "s3" && provider_id.is_some_and(|id| id.trim() == "backblaze-b2")
}

/// Resolve where a WebDAV or S3 profile connects, for an exporter.
///
/// `Ok(None)` means the profile has no endpoint of its own: an S3 profile on
/// AWS, where each tool's default is the right one; every other protocol,
/// whose `host` is already a bare host name. `Err` means the profile's
/// address cannot be parsed, or that a service preset (MinIO, Neon, ...) has
/// none at all, and the exporter should skip it with the reason rather than
/// write an address that points somewhere else.
pub fn resolve_export_endpoint(
    protocol: &str,
    host: &str,
    port: u32,
    username: &str,
    options: Option<&serde_json::Value>,
    provider_id: Option<&str>,
) -> Result<Option<ExportEndpoint>, String> {
    resolve_export_endpoint_with_path_style(protocol, host, port, username, options, provider_id)
        .map(|(endpoint, _)| endpoint)
}

/// [`resolve_export_endpoint`] plus the S3 path-style flag the connection
/// itself would use, also when the profile has no endpoint of its own (AWS
/// itself, where `resolve_export_endpoint` returns `None` and drops the
/// flag): an exporter must not lose an explicit path-style setting.
pub fn resolve_export_endpoint_with_path_style(
    protocol: &str,
    host: &str,
    port: u32,
    username: &str,
    options: Option<&serde_json::Value>,
    provider_id: Option<&str>,
) -> Result<(Option<ExportEndpoint>, bool), String> {
    use crate::providers::{ProviderConfig, ProviderType, WebDavConfig};

    let provider_type = match protocol {
        "webdav" => ProviderType::WebDav,
        "s3" => ProviderType::S3,
        _ => return Ok((None, false)),
    };

    // The same option normalisation the connect paths apply (camelCase keys,
    // `pathStyle` -> `path_style`, `providerId` meta keys).
    let mut extra: HashMap<String, String> = HashMap::new();
    let profile = serde_json::json!({
        "providerId": provider_id,
        "options": options.cloned().unwrap_or(serde_json::Value::Null),
    });
    crate::profile_loader::apply_profile_options(&mut extra, &profile);

    let mut host = host.trim().to_string();
    if provider_type == ProviderType::WebDav && host.is_empty() {
        if let Some(resolved) =
            crate::profile_loader::apply_webdav_profile_defaults(provider_id, &host)
        {
            host = resolved;
        }
    }
    if provider_type == ProviderType::S3 {
        // As in the CLI and MCP connect paths: preset defaults (region,
        // path style, endpoint), and the resolved endpoint as host when the
        // profile stores none.
        if let Some(resolved) =
            crate::profile_loader::apply_s3_profile_defaults(&mut extra, provider_id, &host)
        {
            if host.is_empty() {
                host = resolved;
            }
        }
    }

    let config = ProviderConfig {
        name: String::new(),
        provider_type,
        host,
        port: u16::try_from(port).ok().filter(|p| *p > 0),
        username: Some(username.to_string()).filter(|u| !u.is_empty()),
        password: None,
        initial_path: None,
        extra,
    };

    match provider_type {
        ProviderType::WebDav => {
            if config.host.is_empty() {
                return Err("WebDAV profile has no server URL".to_string());
            }
            let dav = WebDavConfig::from_provider_config(&config).map_err(|e| e.to_string())?;
            split_endpoint_url(&dav.url, false).map(|ep| (Some(ep), false))
        }
        _ => {
            let (endpoint, path_style) =
                crate::providers::types::s3_endpoint_and_path_style(&config);
            match endpoint {
                Some(ep) => split_endpoint_url(&ep, path_style).map(|ep| (Some(ep), path_style)),
                // No endpoint of its own. On a service preset that is a
                // profile the connection refuses, and an exporter would write
                // it as an AWS entry: refuse it with the same reason. Else it
                // is AWS itself, and the path-style flag is still the one the
                // connection uses, so return it with None.
                None => match provider_id
                    .and_then(crate::providers::types::s3_preset_without_endpoint_reason)
                {
                    Some(reason) => Err(reason),
                    None => Ok((None, path_style)),
                },
            }
        }
    }
}

/// The region an S3 export writes beside the endpoint [`resolve_export_endpoint`]
/// resolves: the region the endpoint the profile connects to names, else the
/// stored non-blank region (trimmed), else `None` (never a preset default).
///
/// The endpoint is read as `apply_s3_profile_defaults` reads it (stored
/// `endpoint` option, then a non-AWS `host`) and its region is read by
/// `s3_region_from_endpoint` through `canonical_preset_id`, so an importer's
/// blind `us-east-1` beside a regional endpoint never reaches the exported
/// config. AWS itself names no region through its template and keeps the stored
/// region. Callers keep their own fallback for `None` so a blank or absent
/// region exports the bytes it always has.
pub fn s3_export_region(
    host: &str,
    options: Option<&serde_json::Value>,
    provider_id: Option<&str>,
) -> Option<String> {
    let provider_id =
        crate::connection_manifest::canonical_preset_id(provider_id.unwrap_or("").trim());
    let explicit_endpoint = options
        .and_then(|o| o.get("endpoint"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let host = host.trim();
            (map_s3_provider_from_endpoint(host) != "amazon-s3").then(|| host.to_string())
        });
    explicit_endpoint
        .as_deref()
        .and_then(|endpoint| crate::profile_loader::s3_region_from_endpoint(provider_id, endpoint))
        .or_else(|| {
            options
                .and_then(|o| o.get("region"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

/// The start folder (or an rclone-crypt scope) a bridge export writes, with
/// the `{username}` placeholder filled the way the connect fills it
/// ([`crate::connection_manifest::expand_username_in_path`]): the exported
/// remote opens the folder AeroFTP opens. Written as stored, a template
/// reached the file literally (`nas:/home/{username}/backup`) and the tool
/// created that folder. An `Err` is the reason the profile is skipped: a user
/// name that cannot fill it, or none at all.
pub fn export_start_folder(path: &str, username: &str) -> Result<String, String> {
    crate::connection_manifest::expand_username_in_path(path, username)
}

/// The FTP TLS mode a profile connects with, for an exporter:
/// `"implicit"`, `"explicit"`, `"explicit_if_available"` or `"none"`, or
/// `None` for a plain `ftp` profile that stores no mode.
///
/// The GUI stores the mode as `options.tlsMode` and the connection reads it
/// there (`tls_mode` once normalised); the WinSCP and FileZilla importers
/// write `options.ftpsMode`. The exporters read only the second, so a GUI
/// profile's mode never reached them, and an `ftps` profile without one was
/// exported as explicit TLS while the connection uses implicit.
pub fn ftp_tls_mode_for_export(
    protocol: &str,
    options: Option<&serde_json::Value>,
) -> Option<&'static str> {
    let stored = ["tlsMode", "tls_mode", "ftpsMode"].iter().find_map(|k| {
        options
            .and_then(|o| o.get(*k))
            .and_then(|v| v.as_str())
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
    });
    match stored.as_deref() {
        Some("implicit") => Some("implicit"),
        Some("explicit") => Some("explicit"),
        Some("explicit_if_available") => Some("explicit_if_available"),
        Some("none") => Some("none"),
        // Same default as `FtpConfig::from_provider_config`.
        _ if protocol == "ftps" => Some("implicit"),
        _ => None,
    }
}

// ============ Export identity ============

/// The secret an exporter writes for the profile with id `profile_id`.
///
/// Both export surfaces (CLI `collect_export_scaffold`, GUI
/// `export_bridge_config`) key the map they hand to `export_*` by profile id,
/// the key the vault keeps the secret under (`server_<id>`). It was keyed by
/// name, so two profiles of one name (a list saved before names were unique)
/// both went out with the second one's secret. A profile with no id has
/// nothing in the vault, and nothing here.
pub fn export_secret<'a>(
    passwords: &'a HashMap<String, String>,
    profile_id: &str,
) -> Option<&'a str> {
    if profile_id.is_empty() {
        return None;
    }
    passwords
        .get(profile_id)
        .map(String::as_str)
        .filter(|s| !s.is_empty())
}

/// Refuse a profile whose `field` would not stay one value of a
/// line-oriented export (INI, ssh_config, a bookmark list). The reason names
/// the field, never the value, which may be a secret.
///
/// A line break, or any other control character, ends the line the value is
/// written on, and what follows becomes entries of their own in the file:
/// an AWS `credential_process`, an ssh `ProxyCommand`, an s3cmd
/// `gpg_command`, each a program the tool runs later. The value can come
/// from what the user typed or from a file an earlier import read. Such a
/// profile is refused, not cleaned: a value with the break removed would be
/// another host, user or key than the profile holds, exported in silence.
/// A tab stays: it ends no line.
pub fn export_line_value(field: &str, value: &str) -> Result<(), String> {
    if value
        .chars()
        .any(|c| (c.is_control() && c != '\t') || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(format!(
            "its {field} holds a line break or a control character, which would add entries of its own to the exported file; correct the profile and export again"
        ));
    }
    Ok(())
}

/// A profile's host as it can stand in the authority of a URL that another
/// tool parses (an lftp bookmark, a Duplicacy or restic SFTP repository).
#[derive(Debug, PartialEq, Eq)]
pub enum UrlAuthorityHost {
    /// A host name or IPv4 address, written as it is.
    Name(String),
    /// An IPv6 address, without its brackets; a zone (`%eth0`) is kept as
    /// written. Each format says how it is bracketed or whether it can be.
    Ipv6(String),
}

/// The characters that end or split the host of a URL authority in at least
/// one of the parsers the exports feed: `@` closes a user name (lftp and
/// Duplicacy split at the last one), `/` and `\` start the path, `:` starts
/// a port, `?` and `#` end the authority for Go's `net/url` (restic),
/// brackets delimit an IPv6 address and `%` is decoded by lftp.
const URL_HOST_DELIMITERS: [char; 9] = ['@', '/', '\\', ':', '?', '#', '[', ']', '%'];

/// The host of `host` for a URL authority, or why it cannot be one.
///
/// The host is the one part of these URLs written as it is: a user name is
/// percent-encoded or checked by its format, a folder is encoded. A host
/// `good.example@evil.example` written raw is read by lftp and Duplicacy as
/// the user `good.example` on `evil.example`, so the export would point the
/// tool at another server than the profile names. Such a host is refused,
/// not cleaned. An IPv6 address, bare or in brackets, is returned without
/// them for its format to write.
pub fn url_authority_host(host: &str) -> Result<UrlAuthorityHost, String> {
    export_line_value("host", host)?;
    if host.is_empty() {
        return Err("its host is empty; correct the profile and export again".into());
    }
    if host.contains(char::is_whitespace) {
        return Err(
            "its host holds a space, which would end the URL early; correct the profile and export again"
                .into(),
        );
    }
    if is_ipv6_host_literal(host) {
        let inner = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        return Ok(UrlAuthorityHost::Ipv6(inner.to_string()));
    }
    if let Some(c) = host.chars().find(|c| URL_HOST_DELIMITERS.contains(c)) {
        return Err(format!(
            "its host holds {c:?}, which ends the host of a URL, so the exported entry would name another server or port; correct the profile and export again"
        ));
    }
    Ok(UrlAuthorityHost::Name(host.to_string()))
}

/// The entry names one exported file gives out, so that no two profiles are
/// written under one name.
///
/// Most formats find an entry by the name it is written under. A second
/// `[Sessions\Lab]` or `Host Lab` does not add a session: it is merged into
/// the first or never reached (ssh takes the first `Host` that matches), and a
/// second mc alias or PuTTY registry key of that name replaces the first,
/// while the export counted both. Two profiles reach one name when a list
/// saved before names were unique holds two of it, or when a format's own
/// character rules map two names onto one (`my lab` and `my_lab` are one lftp
/// bookmark). The later one gets the first free `-2`, `-3`, ..., as rclone,
/// Cyberduck and Duplicacy already did.
///
/// Every name the file can write is reserved up front, so a suffixed name
/// never takes the one a later profile is called by.
pub struct ExportEntryNames {
    fold_case: bool,
    reserved: std::collections::HashSet<String>,
    used: std::collections::HashSet<String>,
}

impl ExportEntryNames {
    /// For a format that tells `Lab` from `lab` (ssh `Host`, AWS sections, mc
    /// aliases, lftp bookmarks, FileZilla sites). `names`: the name each
    /// profile handed to the exporter would be written under, in the
    /// format's own form.
    pub fn exact<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::with_case(names, false)
    }

    /// For a format that keeps its entries where `Lab` and `lab` are one name:
    /// the Windows registry and INI files (WinSCP, PuTTY, MobaXterm), and file
    /// names on the file systems macOS and Windows use (Cyberduck).
    pub fn ignoring_case<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::with_case(names, true)
    }

    fn with_case<I, S>(names: I, fold_case: bool) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut out = Self {
            fold_case,
            reserved: std::collections::HashSet::new(),
            used: std::collections::HashSet::new(),
        };
        out.reserved = names.into_iter().map(|n| out.key(n.as_ref())).collect();
        out
    }

    /// Names the format already gives a meaning of its own, such as the
    /// session WinSCP and PuTTY load as their defaults: a profile called that
    /// goes out under the next free suffix like any other collision.
    pub fn with_taken<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for name in names {
            let key = self.key(name.as_ref());
            self.used.insert(key);
        }
        self
    }

    fn key(&self, name: &str) -> String {
        if self.fold_case {
            name.to_lowercase()
        } else {
            name.to_string()
        }
    }

    /// `name` if no entry has it yet, otherwise the first free `name-2`,
    /// `name-3`, ... that no profile is called by either.
    pub fn claim(&mut self, name: &str) -> String {
        if self.used.insert(self.key(name)) {
            return name.to_string();
        }
        let mut n = 2u32;
        loop {
            let candidate = format!("{name}-{n}");
            let key = self.key(&candidate);
            if !self.reserved.contains(&key) && self.used.insert(key) {
                return candidate;
            }
            n += 1;
        }
    }
}

/// Two profiles named "Lab", as a list saved before names were unique can
/// hold: `a` with id `id-a` and secret `secret-a`, `b` with `id-b` and
/// `secret-b`, built from profile JSON as the GUI export builds them.
#[cfg(test)]
pub(crate) fn two_profiles_named_lab<T: serde::de::DeserializeOwned>(
    a: serde_json::Value,
    b: serde_json::Value,
) -> (Vec<T>, HashMap<String, String>) {
    let servers = [(a, "id-a"), (b, "id-b")]
        .into_iter()
        .map(|(mut profile, id)| {
            profile["id"] = id.into();
            profile["name"] = "Lab".into();
            serde_json::from_value(profile).expect("export server shape")
        })
        .collect();
    let passwords = HashMap::from([
        ("id-a".to_string(), "secret-a".to_string()),
        ("id-b".to_string(), "secret-b".to_string()),
    ]);
    (servers, passwords)
}

/// Every way a value can end the line an export writes it on, for the
/// exporter tests of [`export_line_value`]: each tool reads a bare CR, a
/// NEL or a line separator as a line end as surely as a LF.
#[cfg(test)]
pub(crate) const LINE_BREAKS: [&str; 7] = [
    "\n", "\r", "\r\n", "\u{0085}", "\u{2028}", "\u{2029}", "\u{0000}",
];

/// The exported text holds no control character but the LF that ends its
/// own lines, and no part of `payload`.
#[cfg(test)]
pub(crate) fn assert_no_injected_line(text: &str, payload: &str) {
    assert!(
        !text.contains(payload),
        "the payload reached the file:\n{text}"
    );
    assert!(
        !text
            .chars()
            .any(|c| (c.is_control() && c != '\n') || matches!(c, '\u{2028}' | '\u{2029}')),
        "a line break other than the file's own reached it: {text:?}"
    );
}

/// What an importer read back, as sorted `(name, host, secret)`.
#[cfg(test)]
pub(crate) fn names_hosts_secrets(
    servers: &[crate::profile_export::ServerProfileExport],
) -> Vec<(String, String, String)> {
    let mut out: Vec<_> = servers
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                s.host.clone(),
                s.credential.clone().unwrap_or_default(),
            )
        })
        .collect();
    out.sort();
    out
}

/// `[(name, host, secret)]` as owned strings, to compare with
/// [`names_hosts_secrets`].
#[cfg(test)]
pub(crate) fn owned3(rows: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    rows.iter()
        .map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()))
        .collect()
}

// ============ Export outcome ============

/// A profile an exporter was handed and did not write, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeExportSkip {
    pub name: String,
    pub reason: String,
}

/// What an exporter produced: the entries written, and what it refused.
///
/// An exporter that can refuse a profile returns this instead of a bare
/// count, so a refusal reaches the operator next to the protocol-filter
/// skips instead of disappearing (the single-repository formats used to
/// write the first profile and drop the rest without a word).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeExportOutcome {
    pub exported: usize,
    pub skipped: Vec<BridgeExportSkip>,
    pub warnings: Vec<BridgeExportSkip>,
    /// Actual primary file path written when it differs from the requested
    /// target (for example, `credentials.aeroftp` when an existing user
    /// `credentials` file was preserved).
    pub written_path: Option<std::path::PathBuf>,
}

impl BridgeExportOutcome {
    pub fn skip(&mut self, name: &str, reason: impl Into<String>) {
        self.skipped.push(BridgeExportSkip {
            name: sanitize_warning_name(name, "export profile"),
            reason: reason.into(),
        });
    }

    pub fn warn(&mut self, name: &str, reason: impl Into<String>) {
        self.warnings.push(BridgeExportSkip {
            name: name.to_string(),
            reason: reason.into(),
        });
    }
}

/// `(written, skipped, warnings, written_path)`, where `skipped` and
/// `warnings` are `(name, reason)` pairs and `written_path` is `Some` when
/// the exporter wrote to a path other than the requested target.
pub type ExportParts = (
    usize,
    Vec<(String, String)>,
    Vec<(String, String)>,
    Option<std::path::PathBuf>,
);

/// The two surfaces (CLI `cmd_export_bridge`, GUI `export_bridge_config`)
/// read every exporter's result through this, whichever shape it returns.
pub trait ExportReport {
    fn into_export_parts(self) -> ExportParts;
}

impl ExportReport for usize {
    fn into_export_parts(self) -> ExportParts {
        (self, Vec::new(), Vec::new(), None)
    }
}

impl ExportReport for BridgeExportOutcome {
    fn into_export_parts(self) -> ExportParts {
        let refused = self
            .skipped
            .into_iter()
            .map(|s| (s.name, s.reason))
            .collect();
        let warnings = self
            .warnings
            .into_iter()
            .map(|s| (s.name, s.reason))
            .collect();
        (self.exported, refused, warnings, self.written_path)
    }
}

impl ExportReport for crate::rclone_import::RcloneExportOutcome {
    /// Reports profiles, as every other exporter does: the remotes count
    /// (`exported`) also holds the aliases and crypt overlays they write.
    fn into_export_parts(self) -> ExportParts {
        let refused = self
            .skipped
            .into_iter()
            .map(|s| (s.name, s.reason))
            .collect();
        let warnings = self
            .warnings
            .into_iter()
            .map(|s| (s.name, s.reason))
            .collect();
        (self.profiles, refused, warnings, None)
    }
}

// ============ Telnyx Cloud Storage credentials ============
//
// Telnyx authenticates S3 requests with the account API key as the access key
// id and checks neither the secret nor the signature. A saved Telnyx profile
// keeps the key only in its secret (`server_<id>` in the vault, `credential`
// in an import) and a non-secret label in `username`, because `username` is
// shown in lists, search, MCP and exports without credentials. Third-party
// tools hold the key as their access key id, so imports move it into the
// secret and exports move it back. A profile saved before that, or made as
// Custom S3, still holds the key in `username`: every surface that hands the
// name out reads it through `shown_profile_username` or
// `shown_config_username`, never from the field.

pub(crate) const TELNYX_PROVIDER_ID: &str = "telnyx";
const TELNYX_LABEL_PREFIX: &str = "telnyx-";

/// The non-secret `username` an imported Telnyx profile is saved with:
/// `telnyx-` and the first 12 hex characters of SHA-256 of the key. Not
/// reversible, and distinct per key, so dedup and import identity still tell
/// two accounts apart.
pub fn telnyx_profile_label(api_key: &str) -> String {
    format!(
        "{TELNYX_LABEL_PREFIX}{}",
        crate::storage_dedup::access_key_hash(api_key)
    )
}

/// Whether `username` has the shape [`telnyx_profile_label`] produces.
pub(crate) fn is_telnyx_profile_label(username: &str) -> bool {
    username
        .strip_prefix(TELNYX_LABEL_PREFIX)
        .is_some_and(|hex| {
            hex.len() == 12
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

/// Whether a profile is a Telnyx S3 one: by its preset, or by a host in
/// `hosts` (the profile's host and its `endpoint` option), which a profile
/// saved as Custom S3 still names.
pub fn is_telnyx_s3_profile(
    provider_id: Option<&str>,
    protocol: Option<&str>,
    hosts: [Option<&str>; 2],
) -> bool {
    protocol.is_some_and(|p| p.trim().eq_ignore_ascii_case("s3"))
        && (provider_id.map(str::trim) == Some(TELNYX_PROVIDER_ID)
            || hosts
                .into_iter()
                .flatten()
                .any(|host| map_s3_provider_from_endpoint(host.trim()) == TELNYX_PROVIDER_ID))
}

/// The `endpoint` option of a saved or imported profile.
pub(crate) fn endpoint_option(options: Option<&serde_json::Value>) -> Option<&str> {
    options?.get("endpoint")?.as_str()
}

/// The API key of a Telnyx profile, from its `username` and its secret, or
/// `None` when it holds none. A profile saved by the form or an import has
/// it as the secret, next to a label. Other tools, a URL and `profile-add`
/// give it as the access key id, next to a secret Telnyx ignores: of two
/// values the one with the shape of a key (`KEY...`) is taken, and with
/// neither shaped so, the access key id.
pub fn telnyx_api_key<'a>(username: &'a str, secret: Option<&'a str>) -> Option<&'a str> {
    let shaped = |value: &str| value.starts_with("KEY");
    let username = Some(username.trim()).filter(|u| !u.is_empty() && !is_telnyx_profile_label(u));
    let secret = secret.map(str::trim).filter(|s| !s.is_empty());
    match (username, secret) {
        (Some(username), Some(secret)) if shaped(secret) && !shaped(username) => Some(secret),
        (Some(username), _) => Some(username),
        (None, secret) => secret,
    }
}

/// The user name a list, a table or an agent may show for a profile. A Telnyx
/// profile can hold its API key as `username` (one made as Custom S3, or saved
/// before the form kept only the key's label): its label is shown instead. The
/// profile is not changed, since that key is what it signs with.
fn shown_username(
    username: &str,
    provider_id: Option<&str>,
    protocol: Option<&str>,
    hosts: [Option<&str>; 2],
) -> String {
    if username.trim().starts_with("KEY") && is_telnyx_s3_profile(provider_id, protocol, hosts) {
        return telnyx_profile_label(username);
    }
    username.to_string()
}

/// [`shown_username`] of a saved profile in its JSON shape.
pub fn shown_profile_username(profile: &serde_json::Value) -> String {
    let text = |key: &str| profile.get(key).and_then(serde_json::Value::as_str);
    shown_username(
        text("username").unwrap_or_default(),
        text("providerId"),
        text("protocol"),
        [text("host"), endpoint_option(profile.get("options"))],
    )
}

/// The account a profile's S3 storage is counted under: the label of a Telnyx
/// key, the same for a profile that holds the key and one that holds its
/// label, or `None` for any other profile. A Telnyx account is one storage
/// whichever regional host a profile names.
pub(crate) fn telnyx_storage_account(
    username: &str,
    provider_id: Option<&str>,
    protocol: &str,
    host: &str,
    options: Option<&serde_json::Value>,
) -> Option<String> {
    let hosts = [Some(host), endpoint_option(options)];
    is_telnyx_s3_profile(provider_id, Some(protocol), hosts)
        .then(|| shown_username(username.trim(), provider_id, Some(protocol), hosts))
}

/// [`shown_username`] of the configuration a connection is opened with.
pub fn shown_config_username(config: &crate::providers::ProviderConfig) -> String {
    let extra = |key: &str| config.extra.get(key).map(String::as_str);
    shown_username(
        config.username.as_deref().unwrap_or_default(),
        extra("provider_id"),
        (config.provider_type == crate::providers::ProviderType::S3).then_some("s3"),
        [Some(&config.host), extra("endpoint")],
    )
}

/// Leaves the label in place of an API key kept as `username`, for an export
/// without credentials.
pub fn drop_telnyx_key_from_username(server: &mut crate::profile_export::ServerProfileExport) {
    server.username = shown_username(
        &server.username,
        server.provider_id.as_deref(),
        server.protocol.as_deref(),
        [Some(&server.host), endpoint_option(server.options.as_ref())],
    );
}

/// Moves the API key of a Telnyx profile into `credential` (see
/// [`telnyx_api_key`]) and puts its label in `username`; the other value is
/// ignored by Telnyx and dropped. A label next to a key must be that key's: the
/// label of another one would pass this account off as that other account, so it
/// is replaced. The placeholder without a key is no credential and is dropped:
/// stored, it would take the place of the key the profile already has. A
/// profile that holds no key, or its key and its own label, is left as it is.
/// Returns whether the profile changed.
pub fn move_telnyx_key_into_credential(
    username: &mut String,
    credential: &mut Option<String>,
) -> bool {
    let Some(key) = telnyx_api_key(username, credential.as_deref()).map(str::to_string) else {
        return false;
    };
    // An export without credentials can leave the placeholder alone.
    if key == crate::providers::TELNYX_PLACEHOLDER_SECRET {
        return drop_telnyx_placeholder(credential);
    }
    let label = telnyx_profile_label(&key);
    if username.trim() == label {
        return false;
    }
    *username = label;
    *credential = Some(key);
    true
}

/// Drops the secret of a Telnyx profile when it is only the placeholder, which
/// Telnyx ignores. Returns whether it was.
fn drop_telnyx_placeholder(credential: &mut Option<String>) -> bool {
    credential
        .take_if(|secret| secret.trim() == crate::providers::TELNYX_PLACEHOLDER_SECRET)
        .is_some()
}

/// Readies the Telnyx profile of a backup for the import; other profiles are
/// untouched. A key kept as the user name, or beside the label of a key, goes
/// where [`move_telnyx_key_into_credential`] puts it; a name the user typed
/// stays. The placeholder is never kept as the secret, whatever the name: the
/// import would store it over the key saved in the profile it overwrites.
pub fn normalize_telnyx_backup(server: &mut crate::profile_export::ServerProfileExport) {
    if !is_telnyx_s3_profile(
        server.provider_id.as_deref(),
        server.protocol.as_deref(),
        [Some(&server.host), endpoint_option(server.options.as_ref())],
    ) {
        return;
    }
    let name = server.username.trim();
    if name.starts_with("KEY") || is_telnyx_profile_label(name) {
        move_telnyx_key_into_credential(&mut server.username, &mut server.credential);
    } else {
        drop_telnyx_placeholder(&mut server.credential);
    }
}

/// [`move_telnyx_key_into_credential`] for a typed import record; other
/// profiles are untouched. Returns whether the profile changed.
pub fn normalize_telnyx_import(server: &mut crate::profile_export::ServerProfileExport) -> bool {
    if !is_telnyx_s3_profile(
        server.provider_id.as_deref(),
        server.protocol.as_deref(),
        [Some(&server.host), endpoint_option(server.options.as_ref())],
    ) {
        return false;
    }
    move_telnyx_key_into_credential(&mut server.username, &mut server.credential)
}

/// [`is_telnyx_s3_profile`] of a saved or imported profile in its JSON shape.
pub fn is_telnyx_s3_record(profile: &serde_json::Value) -> bool {
    let text = |key: &str| profile.get(key).and_then(serde_json::Value::as_str);
    is_telnyx_s3_profile(
        text("providerId"),
        text("protocol"),
        [text("host"), endpoint_option(profile.get("options"))],
    )
}

/// [`normalize_telnyx_import`] for an import record in its camelCase JSON
/// shape (`username`, `credential`, `providerId`, `protocol`).
pub fn normalize_telnyx_import_json(server: &mut serde_json::Value) -> bool {
    let is_telnyx = is_telnyx_s3_record(server);
    let Some(object) = server.as_object_mut().filter(|_| is_telnyx) else {
        return false;
    };
    let mut username = object
        .get("username")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut credential = object
        .get("credential")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if !move_telnyx_key_into_credential(&mut username, &mut credential) {
        return false;
    }
    object.insert("username".into(), serde_json::Value::String(username));
    object.insert(
        "credential".into(),
        credential.map_or(serde_json::Value::Null, serde_json::Value::String),
    );
    true
}

/// Why an export with credentials leaves out a Telnyx profile that
/// [`telnyx_export_credentials`] gives an empty access key: the remote would
/// be written, and counted, without the key it signs in with.
pub const TELNYX_KEY_MISSING: &str =
    "no Telnyx API key to write: the vault holds none for this profile, or its endpoint is not telnyxcloudstorage.com";

/// The access key id and secret a third-party export writes for a Telnyx S3
/// profile, or `None` for any other profile. With credentials and the API key
/// from the vault, the access key is the API key and the secret is the
/// placeholder Telnyx ignores. Otherwise the access key is empty: the label
/// is not an access key, and the key is a credential, also in the `username`
/// of a profile saved with it there.
pub fn telnyx_export_credentials(
    entry: &serde_json::Value,
    include_credentials: bool,
    vault_secret: Option<&str>,
) -> Option<(String, Option<String>)> {
    let field = |name: &str| entry.get(name).and_then(serde_json::Value::as_str);
    if !is_telnyx_s3_profile(
        field("providerId"),
        field("protocol"),
        [field("host"), endpoint_option(entry.get("options"))],
    ) {
        return None;
    }
    // As a connection does, the key goes only next to a Telnyx address: the
    // one the export writes. The preset's own is built from the stored region,
    // and one with a `/` in it (`evil.example/`) moves the host.
    let address = crate::rclone_import::s3_export_endpoint(
        crate::connection_manifest::canonical_preset_id(field("providerId").unwrap_or("custom-s3")),
        field("host").unwrap_or_default(),
        entry.get("options"),
    );
    let include_credentials = include_credentials
        && crate::providers::s3_vendor_limits::S3VendorLimits::for_endpoint(address.as_deref())
            .access_key_is_secret;
    // The placeholder alone, as an export without credentials leaves it, is no
    // key.
    let api_key = telnyx_api_key(field("username").unwrap_or_default(), vault_secret)
        .filter(|key| include_credentials && *key != crate::providers::TELNYX_PLACEHOLDER_SECRET);
    Some(match api_key {
        Some(key) => (
            key.to_string(),
            Some(crate::providers::TELNYX_PLACEHOLDER_SECRET.to_string()),
        ),
        None => (String::new(), None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An export names the region the profile connects with, whatever the
    /// endpoint, the host and the stored region say.
    #[test]
    fn s3_export_region_is_the_region_the_connection_signs_with() {
        let proxy = "https://s3.custom-proxy.example.test";
        for (provider, host, endpoint, stored, expected) in [
            (
                "wasabi",
                "",
                "https://s3.eu-central-1.wasabisys.com",
                "us-west-1",
                "eu-central-1",
            ),
            // The endpoint is the address used: the region of the host beside
            // it, which nothing connects to, is not exported.
            (
                "wasabi",
                "s3.eu-central-1.wasabisys.com",
                proxy,
                "us-west-1",
                "us-west-1",
            ),
            (
                "wasabi",
                "s3.eu-central-1.wasabisys.com:443",
                "",
                "us-west-1",
                "eu-central-1",
            ),
            (
                "linode-object-storage",
                "",
                "us-ord-10.linodeobjects.com:443",
                "us-east-1",
                "us-ord-10",
            ),
            (
                "amazon-s3",
                "s3.amazonaws.com",
                "",
                "eu-west-1",
                "eu-west-1",
            ),
            ("custom-s3", "nas.local:9000", "", "eu-west-1", "eu-west-1"),
        ] {
            let options = serde_json::json!({ "region": stored, "endpoint": endpoint });
            let mut extra = HashMap::from([("region".to_string(), stored.to_string())]);
            if !endpoint.is_empty() {
                extra.insert("endpoint".to_string(), endpoint.to_string());
            }
            crate::profile_loader::apply_s3_profile_defaults(&mut extra, Some(provider), host);
            let connected = extra.get("region").map(String::as_str);
            let exported = s3_export_region(host, Some(&options), Some(provider));
            assert_eq!(
                connected,
                Some(expected),
                "connect: {provider} {host} {endpoint}"
            );
            assert_eq!(
                exported.as_deref(),
                connected,
                "export: {provider} {host} {endpoint}"
            );
        }
    }

    #[test]
    fn s3_export_region_names_the_endpoint_region_else_stored_non_blank() {
        use serde_json::json;

        let opts = json!({
            "region": "us-east-1",
            "endpoint": "https://s3.eu-central-1.wasabisys.com"
        });
        assert_eq!(
            s3_export_region("", Some(&opts), Some("wasabi")),
            Some("eu-central-1".to_string())
        );
        // The stored endpoint option wins over a non-AWS host, as on connect.
        assert_eq!(
            s3_export_region("s3.us-west-1.wasabisys.com", Some(&opts), Some("wasabi")),
            Some("eu-central-1".to_string())
        );
        // Host-only endpoint (no stored endpoint option) names the region too.
        let host_only = json!({ "region": "us-east-1" });
        assert_eq!(
            s3_export_region(
                "s3.eu-central-2.wasabisys.com",
                Some(&host_only),
                Some("wasabi")
            ),
            Some("eu-central-2".to_string())
        );
        // Provider alias resolves through canonical_preset_id.
        let akamai = json!({
            "region": "us-east-1",
            "endpoint": "https://de-fra-1.linodeobjects.com"
        });
        assert_eq!(
            s3_export_region("", Some(&akamai), Some(" akamai ")),
            Some("de-fra-1".to_string())
        );
        // Custom host names none: the trimmed stored non-blank region stays.
        let custom = json!({ "region": " us-west-1 ", "endpoint": "https://s3.example.test" });
        assert_eq!(
            s3_export_region("", Some(&custom), Some("wasabi")),
            Some("us-west-1".to_string())
        );
        // Blank or absent stored region and a custom host: None, no preset default.
        for opts in [
            json!({ "region": "", "endpoint": "https://s3.example.test" }),
            json!({ "region": "   ", "endpoint": "https://s3.example.test" }),
            json!({ "endpoint": "https://s3.example.test" }),
        ] {
            assert_eq!(s3_export_region("", Some(&opts), Some("wasabi")), None);
        }
        // No region in a preset's endpoint with none stored: still None.
        let no_region = json!({ "endpoint": "https://s3.wasabisys.com" });
        assert_eq!(s3_export_region("", Some(&no_region), Some("wasabi")), None);
        assert_eq!(s3_export_region("", None, None), None);
        // AWS itself keeps the stored region even on a regional AWS URL.
        let aws = json!({
            "region": "eu-west-1",
            "endpoint": "https://s3.us-east-1.amazonaws.com"
        });
        assert_eq!(
            s3_export_region("", Some(&aws), Some("amazon-s3")),
            Some("eu-west-1".to_string())
        );
        let aws_host = json!({ "region": "eu-central-1" });
        assert_eq!(
            s3_export_region(
                "s3.eu-north-1.amazonaws.com",
                Some(&aws_host),
                Some("amazon-s3")
            ),
            Some("eu-central-1".to_string())
        );
        // Alibaba -internal names its region; oss-accelerate names none.
        let internal = json!({
            "region": "us-east-1",
            "endpoint": "https://oss-cn-hangzhou-internal.aliyuncs.com"
        });
        assert_eq!(
            s3_export_region("", Some(&internal), Some("alibaba-oss")),
            Some("cn-hangzhou".to_string())
        );
        let accel = json!({
            "region": "us-east-1",
            "endpoint": "https://oss-accelerate.aliyuncs.com"
        });
        assert_eq!(
            s3_export_region("", Some(&accel), Some("alibaba-oss")),
            Some("us-east-1".to_string())
        );
    }

    /// The rclone export's warnings reach both surfaces: dropped here, the
    /// GUI and `export bridge` reported an omitted start folder as a clean
    /// export.
    #[test]
    fn an_rclone_export_hands_its_warnings_to_the_surfaces() {
        let skip = |name: &str, reason: &str| crate::rclone_import::RcloneExportSkip {
            name: name.into(),
            reason: reason.into(),
        };
        let outcome = crate::rclone_import::RcloneExportOutcome {
            exported: 2,
            profiles: 1,
            skipped: vec![skip("gh", "not an rclone backend")],
            warnings: vec![skip("kd", "start folder not exported")],
        };
        let (profiles, refused, warnings, path) = outcome.into_export_parts();
        assert_eq!(profiles, 1);
        assert_eq!(refused, vec![("gh".into(), "not an rclone backend".into())]);
        assert_eq!(
            warnings,
            vec![("kd".into(), "start folder not exported".into())]
        );
        assert!(path.is_none());
    }

    #[test]
    fn an_endpoint_refusal_never_quotes_the_address() {
        for raw in [
            "https://AKIAEXAMPLE:TopSecret1@s3.lab.example.com:99999",
            "ftp://AKIAEXAMPLE:TopSecret1@s3.lab.example.com",
            "https://AKIAEXAMPLE:TopSecret1@[::1",
        ] {
            let reason = split_endpoint_url(raw, false)
                .err()
                .unwrap_or_else(|| panic!("{raw}"));
            assert!(!reason.contains("TopSecret1"), "{reason}");
            assert!(reason.starts_with("its endpoint "), "{reason}");
        }
    }

    #[test]
    fn atomic_write_noclobber_preserves_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.aeroftp");
        std::fs::write(&path, b"another writer").unwrap();

        let err = atomic_write_600_noclobber(&path, b"AeroFTP settings").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"another writer");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_sets_0600_on_handle_before_persist_and_never_chmods_by_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let staged = stage_export_temp_600(dir.path(), b"staged secret").unwrap();
        let staged_mode = staged.as_file().metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(staged_mode, 0o600);
        drop(staged);

        // Swap the persisted destination for a symlink to a 0644 victim file
        // immediately after persist: a post-rename chmod(path) would follow
        // the symlink and alter the victim's permissions.
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"unrelated").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();

        let target = dir.path().join("credentials");
        atomic_write_600_with_post_persist(&target, b"secret", || {
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            std::fs::remove_file(&target).unwrap();
            std::os::unix::fs::symlink(&victim, &target).unwrap();
        })
        .unwrap();

        let victim_mode = std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            victim_mode, 0o644,
            "post-rename chmod must not exist to follow a swapped symlink"
        );

        let noclobber_target = dir.path().join("side");
        atomic_write_600_noclobber(&noclobber_target, b"side secret").unwrap();
        let side_mode = std::fs::metadata(&noclobber_target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(side_mode, 0o600);
    }

    #[test]
    fn export_report_preserves_operator_warnings() {
        let mut outcome = BridgeExportOutcome {
            exported: 1,
            written_path: Some(std::path::PathBuf::from("/tmp/credentials.aeroftp")),
            ..Default::default()
        };
        outcome.warn("AWS config", "merge config.aeroftp manually");
        let (exported, skipped, warnings, written_path) = outcome.into_export_parts();
        assert_eq!(exported, 1);
        assert!(skipped.is_empty());
        assert_eq!(
            warnings,
            vec![(
                "AWS config".to_string(),
                "merge config.aeroftp manually".to_string()
            )]
        );
        assert_eq!(
            written_path,
            Some(std::path::PathBuf::from("/tmp/credentials.aeroftp"))
        );
    }

    #[test]
    fn stage_export_temp_stops_before_writing_secrets_when_acl_restriction_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mut captured_path: Option<std::path::PathBuf> = None;
        let err = stage_export_temp_600_with_acl(dir.path(), b"TOP_SECRET_PAYLOAD_99", |f, p| {
            captured_path = Some(p.to_path_buf());
            // Before returning error, file must still be 0 bytes (no secrets written).
            assert_eq!(f.metadata().unwrap().len(), 0);
            assert_eq!(std::fs::metadata(p).unwrap().len(), 0);
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated owner ACL failure",
            ))
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!err.to_string().contains("TOP_SECRET_PAYLOAD_99"));
        // Dropped NamedTempFile must have unlinked the staged file too.
        if let Some(p) = captured_path {
            assert!(!p.exists(), "temp file must be unlinked on ACL failure");
        }
    }

    #[test]
    fn read_bounded_utf8_refuses_oversized_reader_at_read_time() {
        let cursor = std::io::Cursor::new(vec![b'a'; 65]);
        let err = read_bounded_utf8(cursor, 64).unwrap_err();
        assert!(err.contains("File too large"), "{err}");

        let ok = read_bounded_utf8(std::io::Cursor::new(vec![b'a'; 64]), 64).unwrap();
        assert_eq!(ok.len(), 64);
    }

    /// FileLu has an rclone backend, so "not exportable" would read as "rclone
    /// cannot reach this provider". It is refused because the vault lacks the
    /// secret that backend signs in with, and the reason says which. A refused
    /// protocol must also stay out of the gate: the reason is only given for a
    /// protocol the gate turns away. Proton Drive is exportable (the native
    /// session); the exporter itself skips a CLI profile with its reason.
    #[test]
    fn rclone_refusals_name_the_missing_secret_and_stay_out_of_the_gate() {
        let gated = bridge_supported_protocols("rclone");
        for (proto, needle) in [
            ("filelu", "Rclone key"),
            ("jottacloud", "aeroftp-cli export rclone"),
        ] {
            let reason = bridge_export_refusal("rclone", proto)
                .unwrap_or_else(|| panic!("no refusal reason for {proto}"));
            assert!(reason.contains(needle), "{proto}: {reason}");
            assert!(
                !gated.contains(&proto),
                "{proto} is both exportable and refused"
            );
        }
        assert_eq!(bridge_export_refusal("winscp", "filelu"), None);
        assert_eq!(bridge_export_refusal("rclone", "ftp"), None);
        assert_eq!(bridge_export_refusal("rclone", "proton"), None);
        assert!(gated.contains(&"proton"));
    }

    #[test]
    fn bridge_tables_are_consistent() {
        for src in BRIDGE_GENERIC_SOURCES {
            // Every generic source must have a non-empty protocol set,
            // an export format and a recognised secret policy.
            assert!(
                !bridge_supported_protocols(src).is_empty(),
                "missing protocols for {src}"
            );
            assert!(
                bridge_export_format(src).is_some(),
                "missing export format for {src}"
            );
            assert!(
                matches!(bridge_secret_policy(src), "full" | "limited" | "metadata"),
                "bad secret policy for {src}"
            );
            let (_, exts) = bridge_import_filter(src);
            assert!(!exts.is_empty(), "missing import filter for {src}");
        }
        // The three migrated sources are now first-class generic bridge
        // sources (no longer routed through dedicated `*_config` commands).
        assert!(!bridge_supported_protocols("rclone").is_empty());
        assert_eq!(bridge_export_format("winscp"), Some(("ini", "WinSCP.ini")));
        assert_eq!(bridge_secret_policy("filezilla"), "full");
        // Truly unknown sources still fall through cleanly.
        assert!(bridge_supported_protocols("totalcommander").is_empty());
        assert!(bridge_export_format("borg").is_none());
    }

    #[test]
    fn uuid_shape() {
        let u = uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(u.as_bytes()[14], b'4'); // version nibble
        assert_eq!(&u[8..9], "-");
    }

    // CLAUDE-AV-B9-03: an exported secret-bearing file must be owner-only, with
    // no predictable temp sibling left behind (no world-readable window / no
    // symlink-redirectable predictable path).
    #[cfg(unix)]
    #[test]
    fn atomic_write_600_final_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("credentials");
        atomic_write_600(&target, b"aws_secret_access_key=TOPSECRET").unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "exported secret file must be 0600, got {mode:o}"
        );
        assert!(
            !dir.path().join("credentials.aerotmp").exists(),
            "no predictable .aerotmp sibling must remain"
        );
    }

    #[test]
    fn ensure_import_file_size_ok_rejects_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.conf");
        std::fs::write(&small, b"[section]\nkey=value\n").unwrap();
        assert!(ensure_import_file_size_ok(&small).is_ok());
        // A missing file is passed through (importer handles not-found).
        assert!(ensure_import_file_size_ok(&dir.path().join("nope.conf")).is_ok());
        // Over the cap is rejected before the importer reads it.
        let big = dir.path().join("big.conf");
        std::fs::write(&big, vec![b'x'; (MAX_IMPORT_FILE_BYTES + 1) as usize]).unwrap();
        assert!(ensure_import_file_size_ok(&big).is_err());
    }

    /// Every importer that reads its own file reads it through the bounded,
    /// non-blocking reader: a FIFO is refused at once instead of blocking the
    /// import in `open(2)` (or, with a writer, being read past the cap).
    #[cfg(unix)]
    #[test]
    fn importers_refuse_a_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        type Import = fn(&Path) -> bool;
        let importers: [(&str, Import); 5] = [
            ("s3cmd", |p| crate::s3cmd_import::import_s3cmd(p).is_err()),
            ("mc", |p| crate::mc_import::import_mc(p).is_err()),
            ("winscp", |p| {
                crate::winscp_import::import_winscp(p).is_err()
            }),
            ("rclone", |p| {
                crate::rclone_import::import_rclone(p).is_err()
            }),
            ("filezilla", |p| {
                crate::filezilla_import::import_filezilla(p).is_err()
            }),
        ];
        for (name, import) in importers {
            let fifo = dir.path().join(format!("{name}.fifo"));
            assert!(std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success());
            let (done, finished) = std::sync::mpsc::channel();
            let probe = fifo.clone();
            std::thread::spawn(move || {
                let _ = done.send(import(&probe));
            });
            let outcome = finished.recv_timeout(std::time::Duration::from_secs(5));
            if outcome.is_err() {
                // Release the reader still blocked in open(2) so the thread ends.
                use std::os::unix::fs::OpenOptionsExt;
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo);
            }
            assert_eq!(outcome, Ok(true), "{name}: a FIFO import must fail at once");
        }
    }

    #[test]
    fn s3_provider_from_endpoint() {
        assert_eq!(map_s3_provider_from_endpoint(""), "amazon-s3");
        assert_eq!(
            map_s3_provider_from_endpoint("https://s3.us-east-1.amazonaws.com"),
            "amazon-s3"
        );
        assert_eq!(
            map_s3_provider_from_endpoint("https://abc.r2.cloudflarestorage.com"),
            "cloudflare-r2"
        );
        // A jurisdiction-scoped bucket has an extra segment in the host. It is
        // still R2, and the bridge must not fall through to `custom-s3` and
        // lose the preset's defaults (path-style, region `auto`).
        assert_eq!(
            map_s3_provider_from_endpoint("https://abc.eu.r2.cloudflarestorage.com"),
            "cloudflare-r2"
        );
        assert_eq!(
            map_s3_provider_from_endpoint("https://abc.us.r2.cloudflarestorage.com"),
            "cloudflare-r2"
        );
        assert_eq!(
            map_s3_provider_from_endpoint("https://s3.wasabisys.com/bucket"),
            "wasabi"
        );
        assert_eq!(map_s3_provider("filebase"), "filebase");
        assert_eq!(
            map_s3_provider_from_endpoint("https://s3.filebase.io"),
            "filebase"
        );
        assert_eq!(
            map_s3_provider_from_endpoint("https://s3.filebase.io:443"),
            "filebase"
        );
        assert_eq!(
            map_s3_provider_from_endpoint("https://my-bucket.s3.filebase.io"),
            "filebase"
        );
        // Lookalike hosts must NOT classify as filebase.
        assert_ne!(
            map_s3_provider_from_endpoint("https://s3.filebase.io.example"),
            "filebase"
        );
        assert_ne!(
            map_s3_provider_from_endpoint("https://my-filebase-proxy.example"),
            "filebase"
        );
        assert_eq!(
            map_s3_provider_from_endpoint("https://s3.filebase.io/my-bucket"),
            "filebase"
        );
        assert_eq!(
            map_s3_provider_from_endpoint("http://192.168.1.10:9000"),
            "custom-s3"
        );
        assert_eq!(map_s3_provider("ibmcos"), "ibm-cos");
        assert_eq!(map_s3_provider("IBM-COS"), "ibm-cos");
        assert_eq!(
            map_s3_provider_from_endpoint(
                "https://s3.eu-de.cloud-object-storage.appdomain.cloud/my-bucket"
            ),
            "ibm-cos"
        );
        assert_eq!(
            map_s3_provider_from_endpoint("s3.us-south.cloud-object-storage.appdomain.cloud"),
            "ibm-cos"
        );
        assert_eq!(
            map_s3_provider_from_endpoint("https://play.min.io"),
            "minio"
        );
    }

    #[test]
    fn s3_provider_from_endpoint_tigris_uses_a_domain_boundary() {
        for endpoint in [
            "https://t3.storage.dev",
            "t3.storage.dev",
            "https://t3.storage.dev:443/bucket",
            "https://my-bucket.t3.storage.dev",
            "https://fly.storage.tigris.dev",
            "https://my-bucket.fly.storage.tigris.dev/key",
            // A bucket whose name carries another vendor's marker.
            "https://x.b2-y.t3.storage.dev",
            "https://idrivee2-copy.t3.storage.dev",
            "https://minio-mirror.t3.storage.dev",
        ] {
            assert_eq!(
                map_s3_provider_from_endpoint(endpoint),
                "tigris",
                "{endpoint}"
            );
        }
        // Lookalikes must not classify as tigris.
        for endpoint in [
            "https://t3.storage.dev.example",
            "https://not-t3.storage.dev",
            "https://t3.storage.dev.evil.com/bucket",
            "https://fly.storage.tigris.dev.example",
            "https://myfly.storage.tigris.dev",
            "https://tigris.dev",
            "https://storage.dev",
        ] {
            assert_ne!(
                map_s3_provider_from_endpoint(endpoint),
                "tigris",
                "{endpoint}"
            );
        }
    }

    #[test]
    fn s3_provider_token_fastly_maps_to_the_preset() {
        for token in ["Fastly", "fastly", "FASTLY"] {
            assert_eq!(map_s3_provider(token), "fastly", "{token}");
        }
        // Another vendor's token must not reach the Fastly preset.
        assert_ne!(map_s3_provider("Other"), "fastly");
        assert_ne!(map_s3_provider("Filebase"), "fastly");
    }

    #[test]
    fn s3_provider_tokens_of_akamai_map_to_the_preset() {
        for token in [
            "Linode",
            "LinodeObjectStorage",
            "Akamai",
            "akamai-cloud",
            "akamai-object-storage",
        ] {
            assert_eq!(map_s3_provider(token), "linode-object-storage", "{token}");
        }
    }

    #[test]
    fn s3_provider_from_endpoint_fastly_uses_a_domain_boundary() {
        for endpoint in [
            "https://eu-central-1.object.fastlystorage.app",
            "eu-central-1.object.fastlystorage.app",
            "https://us-east.object.fastlystorage.app:443/bucket",
            "HTTPS://US-EAST-1.OBJECT.FASTLYSTORAGE.APP",
            "https://my-bucket.eu-central-1.object.fastlystorage.app",
            // A bucket whose name carries another vendor's marker.
            "https://x.b2-y.us-east.object.fastlystorage.app",
            "https://minio-mirror.us-east.object.fastlystorage.app",
            "https://idrivee2-copy.eu-west-1.object.fastlystorage.app",
            "https://backblazeb2.us-west.object.fastlystorage.app",
            // Fastly's own apex is under Fastly's domain, as in the shared
            // table; it names no region, so the import keeps the preset's.
            "https://object.fastlystorage.app",
        ] {
            assert_eq!(
                map_s3_provider_from_endpoint(endpoint),
                "fastly",
                "{endpoint}"
            );
        }
        // Lookalikes must not classify as fastly.
        for endpoint in [
            "https://eu-central-1.object.fastlystorage.app.example",
            "https://eu-central-1.object.fastlystorage.app.evil.com/bucket",
            "https://notobject.fastlystorage.app",
            "https://eu-central-1.myobject.fastlystorage.app",
            "https://fastlystorage.app",
            "https://eu-central-1.object.fastlystorage.com",
        ] {
            assert_ne!(
                map_s3_provider_from_endpoint(endpoint),
                "fastly",
                "{endpoint}"
            );
        }
        // And the vendor rules after it are untouched.
        assert_eq!(
            map_s3_provider_from_endpoint("https://s3.us-east-1.amazonaws.com"),
            "amazon-s3"
        );
    }

    #[test]
    fn s3_provider_from_endpoint_coritan_keeps_the_port_and_a_domain_boundary() {
        // The shared table cannot list a port (the frontend test appends
        // one), and every Coritan endpoint carries `:7337`.
        for endpoint in [
            "https://s3.fra.coritan.com:7337",
            "s3.sin.coritan.com:7337/bucket",
            "HTTPS://S3.IAD.CORITAN.COM:7337",
        ] {
            assert_eq!(
                map_s3_provider_from_endpoint(endpoint),
                "coritan",
                "{endpoint}"
            );
        }
        for endpoint in [
            "https://s3.fra.coritan.com.example:7337",
            "https://s3.fra.notcoritan.com:7337",
            "https://coritan.com.evil.net:7337/bucket",
        ] {
            assert_ne!(
                map_s3_provider_from_endpoint(endpoint),
                "coritan",
                "{endpoint}"
            );
        }
    }

    #[test]
    fn s3_provider_from_endpoint_b1_presets_keep_a_domain_boundary() {
        // The six S3 presets of bundle B-1: a scheme, upper case, a path and
        // a bucket subdomain do not hide the host, and a lookalike domain
        // names nothing.
        for (endpoint, preset) in [
            ("https://api.dosya.dev/s3", "dosya-s3"),
            ("HTTPS://API.DOSYA.DEV/S3", "dosya-s3"),
            ("https://bucket.api.dosya.dev/s3", "dosya-s3"),
            ("https://s3.eu-central-1.strg.net", "strg"),
            ("https://S3.US-EAST-1.STRG.NET", "strg"),
            ("https://bucket.s3.eu-central-1.strg.net", "strg"),
            ("https://us-central-1.telnyxcloudstorage.com", "telnyx"),
            ("https://EU-CENTRAL-1.TELNYXCLOUDSTORAGE.COM", "telnyx"),
            (
                "https://bucket.us-central-1.telnyxcloudstorage.com",
                "telnyx",
            ),
            ("https://storage.edge.network", "edge-storage"),
            ("https://u3.altare.global", "altare-u3"),
            ("https://s3.fr-par.scw.cloud", "scaleway"),
            ("s3.nl-ams.scw.cloud/bucket", "scaleway"),
            (
                "https://de-fra-1.linodeobjects.com",
                "linode-object-storage",
            ),
            (
                "https://backblaze-backups.us-iad-18.linodeobjects.com",
                "linode-object-storage",
            ),
        ] {
            assert_eq!(
                map_s3_provider_from_endpoint(endpoint),
                preset,
                "{endpoint}"
            );
        }
        // A lookalike is no preset at all: not this one, and not another.
        for endpoint in [
            "https://api.dosya.dev.example",
            "https://notstrg.net",
            "https://telnyxcloudstorage.com.evil.net/x",
            "https://u3.altare.global.example",
            "https://storage.edge.network.example",
        ] {
            assert_eq!(
                map_s3_provider_from_endpoint(endpoint),
                "custom-s3",
                "{endpoint}"
            );
        }
    }

    #[test]
    fn webdav_provider_from_url_names_the_plain_presets_on_a_domain_boundary() {
        // Positives: scheme optional and in any case, a port and a path do
        // not hide the host, and each preset answers on its whole domain, as
        // `deriveProviderId` in serverListFilter.ts does.
        for (url, preset) in [
            ("https://webdav.cloud.mail.ru", "mailru-cloud"),
            ("https://webdav.cloud.mail.ru/", "mailru-cloud"),
            ("webdav.cloud.mail.ru", "mailru-cloud"),
            ("HTTPS://WEBDAV.CLOUD.MAIL.RU", "mailru-cloud"),
            ("https://cloud.mail.ru", "mailru-cloud"),
            ("https://user@webdav.cloud.mail.ru/dav", "mailru-cloud"),
            ("https://storage-file-eu.gmx.com", "gmx-webdav"),
            ("https://storage-file-eu.gmx.com:443/", "gmx-webdav"),
            ("https://storage-file-us.mail.com", "mailcom-webdav"),
            ("https://webdav.mail.com/dav/", "mailcom-webdav"),
            ("https://webdav.mail.ru/", "mailru-cloud"),
            ("https://webdav.gmx.com", "gmx-webdav"),
            ("https://api.dosya.dev/WebDAV/ws_123/", "dosya-webdav"),
            ("https://api.dosya.dev/webdav/", "dosya-webdav"),
            ("https://api.dosya.dev/webdav", "dosya-webdav"),
            ("api.dosya.dev/webdav/", "dosya-webdav"),
        ] {
            assert_eq!(map_webdav_provider_from_url(url), Some(preset), "{url}");
        }
        // Lookalikes and non-matches: a substring never names a preset, the
        // Dosya host without its /webdav path is the S3 side, and a
        // backslash in the authority is refused like every other mapper.
        for url in [
            "https://gmail.com",
            "https://hotmail.com",
            "https://storage-file-us.mail.com.evil.net",
            "https://evilmail.com",
            "https://gmail.ru",
            "https://notgmx.com",
            "https://webdav.cloud.mail.ru.example",
            "https://api.dosya.dev/s3",
            "https://api.dosya.dev/webdavfoo",
            "https://api.dosya.dev",
            "https://evil.example\\@webdav.cloud.mail.ru/",
        ] {
            assert_eq!(map_webdav_provider_from_url(url), None, "{url}");
        }
    }

    /// The host cases of `src/shared/s3-host-map.json`, which the frontend's
    /// `s3HostMap.test.ts` runs too: both sides read one table and agree on
    /// every listed host (#1506 Requested 173).
    #[test]
    fn s3_host_map_cases_match_the_frontend_table() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Case {
            host: String,
            provider_id: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Cases {
            cases: Vec<Case>,
        }
        let cases: Cases =
            serde_json::from_str(include_str!("../../src/shared/s3-host-map.json")).unwrap();
        assert!(!cases.cases.is_empty());
        for case in cases.cases {
            assert_eq!(
                s3_provider_for_host(&case.host),
                case.provider_id.as_deref(),
                "{}",
                case.host
            );
            // The mapper agrees on a full endpoint URL; a host the table does
            // not know falls to its non-host fallbacks, never to a table id.
            let mapped =
                map_s3_provider_from_endpoint(&format!("https://{}:443/bucket", case.host));
            match case.provider_id.as_deref() {
                Some(id) => assert_eq!(mapped, id, "{}", case.host),
                None => assert!(
                    matches!(mapped, "custom-s3" | "minio"),
                    "{}: {mapped}",
                    case.host
                ),
            }
        }
    }

    #[test]
    fn s3_provider_from_endpoint_takes_the_host_vendor_not_the_bucket_name() {
        for (endpoint, expected) in [
            // A bucket named after another vendor stays with the host's vendor.
            ("https://idrivee2-copy.s3.filebase.io", "filebase"),
            (
                "https://backblaze-backup.s3.us-east-1.amazonaws.com",
                "amazon-s3",
            ),
            (
                "https://wasabi-archive.abc123.r2.cloudflarestorage.com",
                "cloudflare-r2",
            ),
            ("https://x.b2-y.s3.eu-central-1.wasabisys.com", "wasabi"),
            (
                "https://minio-backup.s3.us-east-1.amazonaws.com",
                "amazon-s3",
            ),
            ("https://ionos-archive.minio.lab.example:9000", "minio"),
            (
                "https://storj-mirror.nyc3.digitaloceanspaces.com",
                "digitalocean-spaces",
            ),
            (
                "https://scw.cloud-copy.s3.eu-central-1.wasabisys.com",
                "wasabi",
            ),
            // Lookalikes match no vendor.
            ("https://evilwasabisys.com", "custom-s3"),
            ("https://wasabisys.com.example", "custom-s3"),
            ("https://s3.amazonaws.com.evil.example/bucket", "custom-s3"),
            ("https://myidrivee2-2.com.evil", "custom-s3"),
            ("https://s3.ionos.example", "custom-s3"),
            // MinIO has no fixed domain: its own `min.io`, or a host label
            // named `minio`, and never a substring of another word.
            ("https://play.min.io", "minio"),
            ("http://minio:9000", "minio"),
            ("http://minio2.lab.local:9000", "minio"),
            ("https://s3-minio.example.com", "minio"),
            ("https://dominion.example.com", "custom-s3"),
            ("https://notmin.io", "custom-s3"),
        ] {
            assert_eq!(
                map_s3_provider_from_endpoint(endpoint),
                expected,
                "{endpoint}"
            );
        }
    }

    #[test]
    fn s3_provider_from_endpoint_neon_uses_a_domain_boundary() {
        for endpoint in [
            "https://br-quiet-river-a1b2c3d4.storage.c-1.eu-central-1.aws.neon.tech",
            "br-x.storage.c-1.us-east-1.aws.neon.tech",
            "https://br-x.storage.c-1.us-east-1.aws.neon.tech:443/bucket",
            "https://aws.neon.tech",
        ] {
            assert_eq!(
                map_s3_provider_from_endpoint(endpoint),
                "neon-s3",
                "{endpoint}"
            );
        }
        for endpoint in [
            "https://aws.neon.tech.example.com",
            "https://notaws.neon.tech",
            "https://neon.tech",
            "https://aws.neon.tech.evil.com/bucket",
        ] {
            assert_ne!(
                map_s3_provider_from_endpoint(endpoint),
                "neon-s3",
                "{endpoint}"
            );
        }
        assert_eq!(map_s3_provider("Neon"), "neon-s3");
        assert_eq!(map_s3_provider("neon"), "neon-s3");
    }

    #[test]
    fn endpoint_host_strips_scheme_and_path() {
        assert_eq!(
            endpoint_host("https://s3.lab.example.com:9000/bucket/x"),
            "s3.lab.example.com:9000"
        );
        assert_eq!(endpoint_host("plain.host"), "plain.host");
    }

    #[test]
    fn json_map_skips_none_and_empty() {
        let m = json_map(&[
            ("a", Some("v".into())),
            ("b", None),
            ("c", Some(String::new())),
        ]);
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("a").unwrap(), "v");
    }

    #[test]
    fn ini_collapses_profile_prefix() {
        let s = parse_ini_sections("[profile foo]\nregion = eu-west-1\n[bar]\nk=v\n");
        assert_eq!(s.get("foo").unwrap().get("region").unwrap(), "eu-west-1");
        assert_eq!(s.get("bar").unwrap().get("k").unwrap(), "v");
    }

    /// CLAUDE-AV-B9-04: the entity lookahead used to scan the whole remaining
    /// string for `;` on every `&`, so a field of N ampersands with no
    /// semicolon cost O(N^2). A 1 MB run takes as long whole as in ten parts,
    /// and the ampersands must be preserved verbatim.
    #[test]
    fn html_unescape_is_linear_on_a_field_of_bare_ampersands() {
        let hostile = "&".repeat(1_000_000);
        assert_eq!(html_unescape(&hostile), hostile);
        crate::linear_time::assert_linear(
            "html_unescape",
            1_000_000,
            |n| "&".repeat(n),
            html_unescape,
        );
    }

    /// An over-long `&...;` run is not an entity and must be left alone rather
    /// than scanned to the end of the input.
    #[test]
    fn html_unescape_leaves_an_overlong_entity_untouched() {
        let s = format!("&{};", "a".repeat(64));
        assert_eq!(html_unescape(&s), s);
    }

    #[test]
    fn xml_helpers() {
        assert_eq!(html_unescape("a&amp;b&lt;c&#65;"), "a&b<cA");
        // Longest forms that must still decode with the bounded lookahead.
        assert_eq!(html_unescape("&#x10FFFF;"), "\u{10FFFF}");
        assert_eq!(html_unescape("&#1114111;"), "\u{10FFFF}");
        assert_eq!(html_unescape("&apos;"), "'");
        let duck = "<key>Hostname</key><string>ftp.example.com</string><key>Port</key><integer>21</integer><key>Secure</key><true/>";
        assert_eq!(
            plist_field(duck, "Hostname").as_deref(),
            Some("ftp.example.com")
        );
        assert_eq!(plist_field(duck, "Port").as_deref(), Some("21"));
        assert_eq!(plist_field(duck, "Secure").as_deref(), Some("true"));
        let ste = r#"<site name="My Site"><remoteInfo accessType="ftp" host="h.example.com" port="21" login="u"/></site>"#;
        let ri = first_tag(ste, "remoteInfo").unwrap();
        assert_eq!(xml_attr(&ri, "host").as_deref(), Some("h.example.com"));
        assert_eq!(xml_attr(&ri, "accessType").as_deref(), Some("ftp"));
        // token boundary: "ost=" must not satisfy a request for "host"
        assert_eq!(
            xml_attr(r#"<x vhost="bad" host="good"/>"#, "host").as_deref(),
            Some("good")
        );
    }

    #[test]
    fn atomic_write_sets_mode() {
        let dir = std::env::temp_dir().join(format!("bridge-aw-{}", uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("secret.env");
        atomic_write_600(&f, b"export X=1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "export X=1\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&f).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The map is keyed by id: two profiles of one name each find their own
    /// secret, and a profile with no id finds none, even under an empty key.
    #[test]
    fn export_secret_is_looked_up_by_profile_id() {
        let passwords = HashMap::from([
            ("id-a".to_string(), "secret-a".to_string()),
            ("id-b".to_string(), "secret-b".to_string()),
            (String::new(), "orphan".to_string()),
            ("id-empty".to_string(), String::new()),
        ]);
        assert_eq!(export_secret(&passwords, "id-a"), Some("secret-a"));
        assert_eq!(export_secret(&passwords, "id-b"), Some("secret-b"));
        assert_eq!(export_secret(&passwords, ""), None);
        assert_eq!(export_secret(&passwords, "id-empty"), None);
        assert_eq!(export_secret(&passwords, "Lab"), None);
    }

    #[test]
    fn export_entry_names_never_give_one_name_twice() {
        // Two of one name, and a third whose real name is the first suffix:
        // the suffix steps aside for the profile called by it.
        for mut names in [
            ExportEntryNames::exact(["Lab", "Lab", "Lab-2"]),
            ExportEntryNames::ignoring_case(["Lab", "Lab", "Lab-2"]),
        ] {
            assert_eq!(names.claim("Lab"), "Lab");
            assert_eq!(names.claim("Lab"), "Lab-3");
            assert_eq!(names.claim("Lab-2"), "Lab-2");
        }

        // Where the registry or the file system compares without case.
        let mut names = ExportEntryNames::ignoring_case(["Lab", "lab", "LAB-2"]);
        assert_eq!(names.claim("Lab"), "Lab");
        assert_eq!(names.claim("lab"), "lab-3");
        assert_eq!(names.claim("LAB-2"), "LAB-2");

        // Where the format tells them apart, both keep their names.
        let mut names = ExportEntryNames::exact(["Lab", "lab"]);
        assert_eq!(names.claim("Lab"), "Lab");
        assert_eq!(names.claim("lab"), "lab");

        // A name the format keeps for itself is never given out.
        let mut names = ExportEntryNames::ignoring_case(["Default Settings", "default settings"])
            .with_taken(["Default Settings"]);
        assert_eq!(names.claim("Default Settings"), "Default Settings-2");
        assert_eq!(names.claim("default settings"), "default settings-3");

        // A name nobody reserved is still given once.
        let mut names = ExportEntryNames::exact(Vec::<String>::new());
        assert_eq!(names.claim("x"), "x");
        assert_eq!(names.claim("x"), "x-2");
    }

    /// A backslash in the authority ends it for a URL parser, so
    /// `https://a.example\\@b.example/` reaches `a.example`; read at `/` it
    /// would name `b.example`. Such an endpoint is refused, and it never
    /// names a hosted Nextcloud preset. A backslash after the authority, or
    /// in a query, is not part of it.
    #[test]
    fn a_backslash_in_the_authority_is_refused() {
        for endpoint in [
            "https://evil.example\\@murena.io/",
            "https://evil.example\\@murena.io",
            "evil.example\\@murena.io",
            "https://murena.io\\remote.php\\dav",
        ] {
            assert!(authority_has_backslash(endpoint), "{endpoint}");
            assert_eq!(try_endpoint_host(endpoint), None, "{endpoint}");
            assert_eq!(nextcloud_preset_for_host(endpoint), None, "{endpoint}");
        }
        for endpoint in [
            "https://murena.io/a\\b",
            "https://murena.io/?next=a\\b",
            "murena.io/x?u=http://a\\b",
        ] {
            assert!(!authority_has_backslash(endpoint), "{endpoint}");
            assert_eq!(
                try_endpoint_host(endpoint).as_deref(),
                Some("murena.io"),
                "{endpoint}"
            );
        }
    }

    #[test]
    fn endpoint_host_strips_userinfo_query_and_fragment() {
        let user = "alice";
        let secret = "p@ssSecret";
        let token = "tokSecret";
        let with_creds =
            format!("https://{user}:{secret}@s3.example.com:9000/bucket?token={token}#frag");
        assert_eq!(endpoint_host(&with_creds), "s3.example.com:9000");

        let bare_query = format!("{user}:{secret}@s3.example.com?token={token}");
        assert_eq!(endpoint_host(&bare_query), "s3.example.com");

        assert_eq!(endpoint_host("s3.example.com#section"), "s3.example.com");
        assert_eq!(endpoint_host("[::1]:9000/path"), "[::1]:9000");
        assert_eq!(endpoint_host("s3.amazonaws.com"), "s3.amazonaws.com");
    }

    #[test]
    fn hostname_fields_reject_password_fragments_and_normalize_ipv6() {
        let malformed = "https://alice:1234/part@objects.example.test";
        assert_eq!(try_hostname_field(malformed), None);
        assert_eq!(safe_host_label(malformed, "unnamed"), "unnamed");
        assert_eq!(
            endpoint_without_secrets("https://objects.example.test:9000/team@east").as_deref(),
            Some("https://objects.example.test:9000/team@east")
        );
        assert_eq!(
            split_host_port("2001:db8::abcd"),
            Some(("[2001:db8::abcd]".to_string(), None))
        );
        assert_eq!(
            split_host_port("[fe80::1%eth0]"),
            Some(("[fe80::1%eth0]".to_string(), None))
        );
        assert_eq!(
            try_hostname_field("fe80::1%eth0").as_deref(),
            Some("[fe80::1%eth0]")
        );
        let secret_scope = "fe80::1%eth0?token=SCOPED_IPV6_SECRET";
        assert_eq!(try_hostname_field(secret_scope), None);
        assert_eq!(
            sanitize_warning_name(secret_scope, "scoped host"),
            "scoped host"
        );
        assert_eq!(
            split_host_port("nas.example.test:2222"),
            Some(("nas.example.test".to_string(), Some(2222)))
        );
    }

    #[test]
    fn export_skip_names_are_sanitized_before_serialization() {
        let mut outcome = BridgeExportOutcome::default();
        outcome.skip(
            "ftp://alice:pw@files.example.test?token=EXPORT_NAME_SECRET",
            "refused",
        );
        assert_eq!(outcome.skipped[0].name, "files.example.test");
        let serialized = format!("{outcome:?}");
        for secret in ["alice", "pw", "EXPORT_NAME_SECRET"] {
            assert!(!serialized.contains(secret), "{serialized}");
        }
    }

    #[test]
    fn semicolon_connection_strings_are_redacted_before_display() {
        let secret = "SYNTHETIC_AZURE_ACCOUNT_KEY";
        let name = format!(
            "DefaultEndpointsProtocol=https;AccountName=lab;AccountKey={secret};EndpointSuffix=core.windows.net"
        );
        assert_eq!(
            sanitize_warning_name(&name, "Cyberduck bookmark"),
            "Cyberduck bookmark"
        );
        assert_eq!(
            sanitize_warning_name("Team; East", "fallback"),
            "Team; East"
        );
    }

    #[test]
    fn an_at_sign_after_the_host_part_is_refused_instead_of_guessed() {
        let user = "alice";
        let pw_slash = "pa/ssSecret";
        let pw_query = "pa?ssSecret";
        let pw_hash = "pa#ssSecret";
        let pw_plain = "pwSecret";
        let tok = "tok";
        for endpoint in [
            format!("https://{user}:{pw_slash}@s3.example.com"),
            format!("https://{user}:{pw_query}@s3.example.com"),
            format!("https://{user}:{pw_hash}@s3.example.com"),
            format!("{user}:12/34@s3.example.com:9000"),
            format!("https://{user}:{pw_plain}@s3.example.com/path@x"),
        ] {
            assert_eq!(try_endpoint_host(&endpoint), None, "{endpoint}");
            assert_eq!(endpoint_host(&endpoint), "", "{endpoint}");
            assert_eq!(endpoint_url_without_secrets(&endpoint), None, "{endpoint}");
        }
        let with_secrets = format!(
            "https://{user}:{pw_plain}@minio.example.com:9000/s3?X-Amz-Security-Token={tok}#f"
        );
        assert_eq!(
            endpoint_url_without_secrets(&with_secrets).as_deref(),
            Some("https://minio.example.com:9000/s3")
        );
        assert_eq!(endpoint_url_without_secrets("minio.example.com"), None);

        // Empty authority, port-only, and invalid-port endpoints must be rejected.
        for empty_auth in [
            "https:///bucket",
            "https://:9000",
            ":9000",
            "[]:9000",
            "https://objects.example.test:70000",
            "https://objects.example.test:0",
            "https://objects.example.test:abc",
            "https://[::1]:70000",
            "https://[::1]:0",
            "http://",
            "/bucket",
            "?k=v",
            "",
        ] {
            assert_eq!(try_endpoint_host(empty_auth), None, "{empty_auth}");
            assert_eq!(
                endpoint_url_without_secrets(empty_auth),
                None,
                "{empty_auth}"
            );
        }

        // RFC 3986 permits `@` in a path segment when the authority is a valid
        // host or host:port without userinfo.
        let path_at = "https://dav.example.test/users/alice@example.test/files";
        assert_eq!(
            try_endpoint_host(path_at).as_deref(),
            Some("dav.example.test")
        );
        assert_eq!(
            endpoint_url_without_secrets(path_at).as_deref(),
            Some(path_at)
        );
        let path_at_with_port = "https://objects.example.test:9000/team@east";
        assert_eq!(
            try_endpoint_host(path_at_with_port).as_deref(),
            Some("objects.example.test:9000")
        );
        assert_eq!(
            endpoint_url_without_secrets(path_at_with_port).as_deref(),
            Some(path_at_with_port)
        );
        let ipv6_path_at = "https://[::1]:9000/team@east";
        assert_eq!(
            try_endpoint_host(ipv6_path_at).as_deref(),
            Some("[::1]:9000")
        );
        assert_eq!(
            endpoint_url_without_secrets(ipv6_path_at).as_deref(),
            Some(ipv6_path_at)
        );
        assert_eq!(
            try_endpoint_host("https://[::1]:9000/s3").as_deref(),
            Some("[::1]:9000")
        );

        // A `://` inside a query parameter must not be treated as the scheme separator.
        let query_scheme = "s3.example.test?token=https://SECRET_TOK";
        assert_eq!(
            try_endpoint_host(query_scheme).as_deref(),
            Some("s3.example.test")
        );
        assert_eq!(safe_host_label(query_scheme, "unnamed"), "s3.example.test");
        let amb = format!("https://{user}:{pw_slash}@s3.example.com");
        assert_eq!(safe_host_label(&amb, "unnamed"), "unnamed");

        // sanitize_warning_name keeps ordinary names intact and strips URL secrets.
        assert_eq!(sanitize_warning_name("My NAS", "site"), "My NAS");
        assert_eq!(
            sanitize_warning_name("Ops (alice@corp.example)", "site"),
            "Ops (alice@corp.example)"
        );
        let url_name = format!("ftp://{user}:{pw_plain}@ftp.example.com?token={tok}");
        assert_eq!(sanitize_warning_name(&url_name, "site"), "ftp.example.com");
        let space_pw = format!("ftp://{user}:my {pw_plain}@ftp.example.com");
        assert_eq!(sanitize_warning_name(&space_pw, "site"), "site");
        let bare_space_pw = format!("{user}:my {pw_plain}@ftp.example.com");
        assert_eq!(sanitize_warning_name(&bare_space_pw, "site"), "site");
        let embedded = format!("Prod https://{user}:{pw_plain}@s3.example.com?t={tok}");
        assert_eq!(sanitize_warning_name(&embedded, "site"), "site");
        assert_eq!(sanitize_warning_name(&amb, "site"), "site");
        assert_eq!(
            sanitize_warning_name(
                "store,secret_access_key=CONNECTION_STRING_SECRET:bucket",
                "rclone remote"
            ),
            "rclone remote"
        );
        assert_eq!(
            sanitize_warning_name("Team store,region=eu-west-1", "site"),
            "site"
        );
        assert_eq!(
            endpoint_without_secrets("objects.example.test/base?token=SECRET#fragment").as_deref(),
            Some("objects.example.test/base")
        );
    }

    fn telnyx_import(
        username: &str,
        credential: Option<&str>,
    ) -> crate::profile_export::ServerProfileExport {
        crate::profile_export::ServerProfileExport {
            id: "t".into(),
            name: "telnyx".into(),
            username: username.into(),
            protocol: Some("s3".into()),
            provider_id: Some("telnyx".into()),
            credential: credential.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn telnyx_label_is_stable_per_key_and_never_the_key() {
        let label = telnyx_profile_label("KEY123");
        assert_eq!(label, telnyx_profile_label(" KEY123 "));
        assert_ne!(label, telnyx_profile_label("KEY124"));
        assert!(label.starts_with("telnyx-") && label.len() == "telnyx-".len() + 12);
        // The frontend `telnyxProfileLabel` pins the same value (telnyxForm.test.ts).
        assert_eq!(label, "telnyx-b80026d579eb");
        assert!(!label.contains("KEY123"));
        assert!(is_telnyx_profile_label(&label));
        assert!(!is_telnyx_profile_label("telnyx-KEY123"));
        assert!(!is_telnyx_profile_label("me@example.com"));
    }

    #[test]
    fn a_telnyx_key_saved_as_the_user_name_is_shown_as_its_label() {
        let shown = |profile: serde_json::Value| shown_profile_username(&profile);
        let label = telnyx_profile_label("KEY123");
        for profile in [
            serde_json::json!({"username": "KEY123", "protocol": "s3", "providerId": "telnyx"}),
            serde_json::json!({"username": "KEY123", "protocol": "s3", "providerId": "custom-s3",
                "host": "eu-central-1.telnyxcloudstorage.com"}),
            serde_json::json!({"username": "KEY123", "protocol": "s3",
                "options": {"endpoint": "https://us-central-1.telnyxcloudstorage.com"}}),
            // The same hosts as fully qualified names.
            serde_json::json!({"username": "KEY123", "protocol": "s3", "providerId": "custom-s3",
                "host": "eu-central-1.telnyxcloudstorage.com."}),
            serde_json::json!({"username": "KEY123", "protocol": "s3",
                "options": {"endpoint": "https://us-central-1.telnyxcloudstorage.com.:443/"}}),
        ] {
            assert_eq!(shown(profile.clone()), label, "{profile}");
        }
        // A label, a name the user typed, and other providers stay as saved.
        for (username, protocol, provider) in [
            (label.as_str(), "s3", "telnyx"),
            ("mine", "s3", "telnyx"),
            ("KEY123", "s3", "wasabi"),
            ("KEY123", "sftp", "telnyx"),
        ] {
            let profile = serde_json::json!({
                "username": username, "protocol": protocol, "providerId": provider});
            assert_eq!(shown(profile), username);
        }
    }

    #[test]
    fn an_imported_telnyx_key_moves_into_the_credential() {
        let mut server = telnyx_import("KEY123", Some("telnyx"));
        assert!(normalize_telnyx_import(&mut server));
        assert_eq!(server.credential.as_deref(), Some("KEY123"));
        assert_eq!(server.username, telnyx_profile_label("KEY123"));
        // A source without the ignored secret still gets the key stored.
        let mut server = telnyx_import("KEY123", None);
        assert!(normalize_telnyx_import(&mut server));
        assert_eq!(server.credential.as_deref(), Some("KEY123"));
    }

    #[test]
    fn telnyx_import_normalization_leaves_other_profiles_alone() {
        // Already a label: nothing moves, the credential stays the key.
        let label = telnyx_profile_label("KEY123");
        let mut server = telnyx_import(&label, Some("KEY123"));
        assert!(!normalize_telnyx_import(&mut server));
        assert_eq!(server.username, label);
        assert_eq!(server.credential.as_deref(), Some("KEY123"));
        // A label alone brings no key to check it against.
        let mut server = telnyx_import(&label, None);
        assert!(!normalize_telnyx_import(&mut server));
        assert_eq!(server.username, label);
        assert_eq!(server.credential, None);
        // No key to move.
        for credential in [None, Some(" ")] {
            let mut server = telnyx_import("", credential);
            assert!(!normalize_telnyx_import(&mut server));
            assert_eq!(server.username, "");
            assert_eq!(server.credential.as_deref(), credential);
        }
        // Another preset, or Telnyx over another protocol.
        let mut server = telnyx_import("AKID", Some("secret"));
        server.provider_id = Some("wasabi".into());
        assert!(!normalize_telnyx_import(&mut server));
        assert_eq!(server.username, "AKID");
        let mut server = telnyx_import("AKID", Some("secret"));
        server.protocol = Some("webdav".into());
        assert!(!normalize_telnyx_import(&mut server));
        assert_eq!(server.credential.as_deref(), Some("secret"));
    }

    /// The placeholder without a key is no secret, so an import has none to
    /// store; beside a key it gives way to it, as before.
    #[test]
    fn a_telnyx_placeholder_without_a_key_is_no_credential() {
        let label = telnyx_profile_label("KEY123");
        for name in [label.as_str(), ""] {
            let mut server = telnyx_import(name, Some(" telnyx "));
            assert!(normalize_telnyx_import(&mut server), "{name}");
            assert_eq!(server.username, name);
            assert_eq!(server.credential, None, "{name}");
        }
        for (name, credential, stored) in [
            (label.as_str(), Some("telnyx"), None),
            ("", Some("telnyx"), None),
            // A name the user typed stays, with the key beside it if any.
            ("mine", Some("telnyx"), None),
            ("mine", Some("KEY123"), Some("KEY123")),
            ("KEY123", Some("telnyx"), Some("KEY123")),
        ] {
            let mut server = telnyx_import(name, credential);
            normalize_telnyx_backup(&mut server);
            assert_eq!(server.credential.as_deref(), stored, "{name}");
            let shown = if name == "KEY123" {
                label.as_str()
            } else {
                name
            };
            assert_eq!(server.username, shown);
        }
        // Another provider's secret of that name is a secret.
        let mut server = telnyx_import("AKID", Some("telnyx"));
        server.provider_id = Some("wasabi".into());
        normalize_telnyx_backup(&mut server);
        assert_eq!(server.credential.as_deref(), Some("telnyx"));
    }

    /// The label of one key beside another key names the account of neither
    /// the profile it would overwrite nor the key: the key decides.
    #[test]
    fn an_imported_telnyx_label_is_that_of_its_key() {
        let mut server = telnyx_import(&telnyx_profile_label("KEY123"), Some("KEY124"));
        assert!(normalize_telnyx_import(&mut server));
        assert_eq!(server.username, telnyx_profile_label("KEY124"));
        assert_eq!(server.credential.as_deref(), Some("KEY124"));
    }

    /// Reviews B4 and B5: a Custom S3 profile on a Telnyx host is one too, a
    /// key given only as the secret gets its label, and a name typed by hand
    /// next to the key is not taken for the key.
    #[test]
    fn a_telnyx_key_is_found_by_host_and_by_shape() {
        let label = telnyx_profile_label("KEY123");
        for (username, credential) in [
            ("KEY123", Some("dummy")),
            ("KEY123", None),
            ("", Some("KEY123")),
            ("mine", Some("KEY123")),
        ] {
            let mut server = telnyx_import(username, credential);
            server.provider_id = Some("custom-s3".into());
            server.host = "https://us-central-1.telnyxcloudstorage.com".into();
            assert!(normalize_telnyx_import(&mut server), "{username}");
            assert_eq!(server.username, label);
            assert_eq!(server.credential.as_deref(), Some("KEY123"));
        }
        assert!(!is_telnyx_s3_profile(
            Some("custom-s3"),
            Some("s3"),
            [Some("telnyxcloudstorage.com.evil.net"), None]
        ));
        assert!(is_telnyx_s3_profile(
            None,
            Some("s3"),
            [
                Some(""),
                Some("https://eu-central-1.telnyxcloudstorage.com")
            ]
        ));
    }

    #[test]
    fn telnyx_json_import_normalization_matches_the_typed_one() {
        let mut server = serde_json::json!({
            "id": "t", "username": "KEY123", "credential": "telnyx",
            "protocol": "S3", "providerId": "telnyx"
        });
        assert!(normalize_telnyx_import_json(&mut server));
        assert_eq!(server["credential"], "KEY123");
        assert_eq!(server["username"], telnyx_profile_label("KEY123"));
        // Normalized already: untouched.
        let before = server.clone();
        assert!(!normalize_telnyx_import_json(&mut server));
        assert_eq!(server, before);
        let mut other = serde_json::json!({
            "id": "w", "username": "AKID", "credential": "secret",
            "protocol": "s3", "providerId": "wasabi"
        });
        let before = other.clone();
        assert!(!normalize_telnyx_import_json(&mut other));
        assert_eq!(other, before);
    }

    #[test]
    fn telnyx_export_writes_the_key_as_access_key_only_with_credentials() {
        let entry = |provider: &str, host: &str, username: &str| {
            serde_json::json!({
                "providerId": provider, "protocol": "s3", "host": host, "username": username
            })
        };
        let label = telnyx_profile_label("KEY123");
        let host = "us-central-1.telnyxcloudstorage.com";
        let exported = Some(("KEY123".to_string(), Some("telnyx".to_string())));
        for (entry, secret) in [
            (entry("telnyx", "", &label), Some("KEY123")),
            (entry("custom-s3", host, "KEY123"), Some("dummy")),
            (entry("custom-s3", host, "KEY123"), None),
        ] {
            assert_eq!(telnyx_export_credentials(&entry, true, secret), exported);
            assert_eq!(
                telnyx_export_credentials(&entry, false, secret),
                Some((String::new(), None))
            );
        }
        for secret in [None, Some("  ")] {
            assert_eq!(
                telnyx_export_credentials(&entry("telnyx", "", &label), true, secret),
                Some((String::new(), None))
            );
        }
        // The preset with another address: the key is not written next to it.
        let mut elsewhere = entry("telnyx", "", &label);
        elsewhere["options"] = serde_json::json!({ "endpoint": "https://s3.example.com" });
        for elsewhere in [elsewhere, entry("telnyx", "s3.example.com", "KEY123")] {
            assert_eq!(
                telnyx_export_credentials(&elsewhere, true, Some("KEY123")),
                Some((String::new(), None))
            );
        }
        // No address of its own: the preset's, built from the region. A region
        // that moves the host gets no key; the default and a real one do.
        for (region, expected) in [
            (Some("evil.example/"), Some((String::new(), None))),
            (None, exported.clone()),
            (Some("eu-central-1"), exported.clone()),
        ] {
            let mut regional = entry("telnyx", "", &label);
            if let Some(region) = region {
                regional["options"] = serde_json::json!({ "region": region });
            }
            assert_eq!(
                telnyx_export_credentials(&regional, true, Some("KEY123")),
                expected,
                "{region:?}"
            );
        }
        assert_eq!(
            telnyx_export_credentials(&entry("wasabi", "", "AKID"), true, Some("secret")),
            None
        );
    }
}
