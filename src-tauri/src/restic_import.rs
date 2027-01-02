// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Import / export a Restic backup-repo "profile".
//!
//! ## The honest note: Restic has NO config file (by design)
//!
//! Unlike rclone, Kopia, or Duplicacy, Restic deliberately does not persist a
//! configuration file anywhere on disk. The repository is a single URL string,
//! supplied at invocation time through one of three runtime sources:
//!
//! 1. the `RESTIC_REPOSITORY` environment variable,
//! 2. the `RESTIC_REPOSITORY_FILE` environment variable (a file whose first
//!    line is that URL), or
//! 3. the `-r` / `--repo <url>` command-line argument.
//!
//! Likewise, repository backend credentials live exclusively in environment
//! variables at runtime (`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`,
//! `B2_ACCOUNT_ID` / `B2_ACCOUNT_KEY`, ...). There is nothing to "scan".
//!
//! Therefore the bridge for Restic is intentionally different from every other
//! source: **`default_restic_config_path()` always returns `None`** and there
//! is no `import_restic(path)` that parses a tool config. Instead the bridge is
//! "URL + env -> profile":
//!
//! - `parse_restic_repo(url)` decomposes the repo URL into a transport,
//! - `import_restic_repo_url(url, env)` enriches it with env-injected creds
//!   (the `env` closure is injected so tests do not touch the real process
//!   environment),
//! - `import_restic(path)` interprets `path` as a `RESTIC_REPOSITORY_FILE`
//!   (reads the first line as the URL) and resolves creds via the real
//!   `std::env::var`, satisfying the common contract surface,
//! - `import_restic_from_env(env)` resolves the URL from
//!   `RESTIC_REPOSITORY` / `RESTIC_REPOSITORY_FILE`.
//!
//! Export is symmetric: Restic's *native* "config" form is a sourceable shell
//! env script. `export_restic` emits exactly that (`# source this file`,
//! `export RESTIC_REPOSITORY='...'`, `export AWS_ACCESS_KEY_ID='...'`, ...),
//! written `0600` because it carries secrets. Restic connects to ONE repo, so
//! the export targets the first profile (and errors if the list is empty).
//!
//! ## Secret policy (enforced)
//!
//! | source of the secret                      | what we do                                            |
//! |-------------------------------------------|-------------------------------------------------------|
//! | backend creds present in injected env     | populate `credential`                                 |
//! | backend creds absent (runtime-only env)   | `credential = None`, `has_stored_credential=Some(false)`, skipped reason "restic creds are runtime env, re-enter" |
//! | sftp (key / agent auth)                    | `credential = None` (no key bytes are ever copied)    |
//! | `rclone:` backend                          | not bridged here: skipped, "import via `aeroftp import rclone`" |
//! | local path / `swift:` / `azure:` / `gs:`   | skipped, "<scheme> backend not bridgeable / local path" |
//!
//! Imported credentials, when present, are stored in our AES-256-GCM vault,
//! upgrading from Restic's plaintext runtime env to authenticated encryption.

use crate::profile_export::ServerProfileExport;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// ============ Repo URL parser ============

/// Decompose a Restic repository URL into a transport tuple.
///
/// Returns `(protocol, provider_id, host, port, initial_path)`:
/// - `s3:s3.amazonaws.com/bucket[/path]` or `s3:https://endpoint/bucket`
///   -> `("s3", map_s3_provider_from_endpoint(host), host, 443, path)`
/// - `b2:bucket:path` -> `("s3", "backblaze-b2", "", 443, Some(bucket))`
/// - `sftp:user@host:/path` or `sftp://user@host:port//path` ->
///   `("sftp", None, host, port, path)`, the port 0 when the repository names
///   none (the user comes from [`parse_restic_sftp`]; [`import_restic_repo_url`]
///   reads the host, port and user ssh connects with from its config)
/// - `rest:https://host/` -> `None`: restic's REST server protocol, which no
///   AeroFTP transport speaks (it is not WebDAV)
/// - `rclone:remote:path` -> `None` (caller chains into the rclone importer)
/// - local path / `swift:` / `azure:` / `gs:` -> `None` (not bridgeable)
pub type ResticRepoTarget = (&'static str, Option<String>, String, u32, Option<String>);

/// Go's `path.Clean`, which restic applies to an SFTP folder: repeated `/`
/// become one, `.` elements go, a `..` takes the element before it (none at
/// the root), a trailing `/` goes; an empty result is `.`.
fn go_path_clean(path: &str) -> String {
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&last) if last != ".." => {
                    parts.pop();
                }
                _ if rooted => {}
                _ => parts.push(".."),
            },
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

/// The start folder of a restic SFTP folder: cleaned as restic cleans it,
/// and none for `.`, the SSH user's home, as for an empty one.
fn restic_folder(path: &str) -> Option<String> {
    let clean = go_path_clean(path);
    (clean != ".").then_some(clean)
}

/// An SFTP repository as restic's `sftp.ParseConfig` reads it:
/// `(user, host, port, folder)`, the port `None` when the repository names
/// none: restic then gives ssh no `-p`, and ssh's config picks it.
///
/// The URL form `sftp://user@host:port//path` goes through Go's `net/url`:
/// the user and the folder are percent-decoded, an IPv6 host is in brackets,
/// and restic drops one leading `/` of the path (`//srv` is `/srv`, `/srv` is
/// the relative `srv`). The short form `sftp:user@host:path` is cut at its
/// first `:`, and the user at the `@` the way `strings.SplitN(host, "@", 3)`
/// does: with two of them the user keeps the first. Either way the folder is
/// then cleaned with [`go_path_clean`], so it is the one restic opens.
fn parse_restic_sftp(url: &str) -> Option<(String, String, Option<u32>, Option<String>)> {
    parse_restic_sftp_any_host(url).filter(|(_, host, _, folder)| {
        restic_ssh_host(host).is_ok() && !folder.as_deref().is_some_and(restic_refuses_folder)
    })
}

/// restic's `sftp.ParseConfig` refuses a folder that, cleaned, starts with
/// `~` ("fails for most sftp servers"); `/~archive` is accepted.
fn restic_refuses_folder(folder: &str) -> bool {
    go_path_clean(folder).starts_with('~')
}

/// Whether restic's `path.Clean` would drop a named segment of `folder`: a
/// `..` after a name (`/a/link/../repo`). restic opens the cleaned `/a/repo`,
/// while the SFTP connection sends the path as written and the server follows
/// `link` first, so the two can open different folders. A leading `..` names
/// no segment and both read it the same way.
fn restic_cleans_away_a_name(folder: &str) -> bool {
    let mut names = 0usize;
    for segment in folder.split('/') {
        match segment {
            "" | "." => {}
            ".." if names > 0 => return true,
            ".." => {}
            _ => names += 1,
        }
    }
    false
}

/// Whether `s` holds a `%` that is not followed by two hex digits, which Go's
/// `net/url` refuses in every part it unescapes (user, host, zone, path,
/// fragment: "invalid URL escape"). `urlencoding::decode` keeps such a `%`
/// as written, so the import would name a folder restic never opens.
fn go_url_bad_escape(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.iter().enumerate().any(|(i, &b)| {
        b == b'%'
            && !(bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
                && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit))
    })
}

/// Whether Go's `net/url` takes `s` as the raw user information of a URL
/// (`validUserinfo`): ASCII letters and digits, `-._:~!$&'()*+,;=%@` and
/// nothing else, so a raw space or a non-ASCII character makes it refuse the
/// URL, where `url::Url` would encode it and read a user.
fn go_url_valid_userinfo(s: &str) -> bool {
    s.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '-' | '.'
                    | '_'
                    | ':'
                    | '~'
                    | '!'
                    | '$'
                    | '&'
                    | '\''
                    | '('
                    | ')'
                    | '*'
                    | '+'
                    | ','
                    | ';'
                    | '='
                    | '%'
                    | '@'
            )
    })
}

/// Whether Go's `net/url` takes `c` raw in a URL host (`shouldEscape` with
/// `encodeHost`): any non-ASCII character, ASCII letters and digits, and
/// `-._~!$&'()*+,;=:[]<>"`.
fn go_url_host_char(c: char) -> bool {
    !c.is_ascii() || c.is_ascii_alphanumeric() || "-._~!$&'()*+,;=:[]<>\"".contains(c)
}

/// Whether Go's `net/url` refuses this raw URL host: in a host it accepts a
/// `%XX` escape only for a byte of `0x80` or more, or `%25`. An IPv6 zone
/// (after `%25` inside brackets) follows other rules and is not checked.
fn go_url_refuses_host_escape(raw_host: &str) -> bool {
    let host = if raw_host.starts_with('[') {
        raw_host.split("%25").next().unwrap_or(raw_host)
    } else {
        raw_host
    };
    let bytes = host.as_bytes();
    bytes.iter().enumerate().any(|(i, &b)| {
        b == b'%'
            && bytes.get(i + 1).is_some_and(|d| (b'0'..=b'7').contains(d))
            && !host[i..].starts_with("%25")
    })
}

/// The host restic gives `ssh`, refused when `ssh` would not read it as one.
/// restic's `buildSSHCommand` passes the host as the first argument to `ssh`,
/// before `-p`, `-l` and `-s sftp`, with no `--` in front: a host that starts
/// with `-` is an option to `ssh` (`-oProxyCommand=...` runs a command).
fn restic_ssh_host(host: &str) -> Result<crate::bridge_shared::UrlAuthorityHost, String> {
    let host = crate::bridge_shared::url_authority_host(host)?;
    if let crate::bridge_shared::UrlAuthorityHost::Name(name) = &host {
        if name.starts_with('-') {
            return Err("its host holds a leading '-', which restic gives ssh as its first argument, so ssh would read it as an option; correct the profile and export again".into());
        }
        // ssh refuses such a host name on its command line ("hostname
        // contains invalid characters"), so restic never connects.
        if !crate::ssh_config_import::ssh_takes_host(name) {
            return Err("its host holds a character ssh refuses in a host name on its command line (a space, a control character, or one of ' ` \" $ \\ ; & < > | ( ) { } ,), so restic could not connect; correct the profile and export again".into());
        }
    }
    Ok(host)
}

fn parse_restic_sftp_any_host(url: &str) -> Option<(String, String, Option<u32>, Option<String>)> {
    if let Some(rest) = url.strip_prefix("sftp://") {
        // Go's `net/url` refuses a URL holding a raw control character;
        // `url::Url` drops a tab or a line break and reads another host.
        if rest.chars().any(|c| c.is_ascii_control()) {
            return None;
        }
        // The authority ends at the first `/`, `?` or `#`. Only it goes
        // through `url::Url`: that parser removes `.` and `..` segments from
        // the path, and `net/url` keeps them (`/../repo` is restic's
        // `../repo`, not `repo`).
        let (authority, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        // `net/url` splits the user off at the last `@`, then refuses a host
        // escape of an ASCII byte (`nas%2Eexample.com`) that `url::Url` would
        // decode into a usable host.
        if go_url_refuses_host_escape(authority.rsplit_once('@').map_or(authority, |(_, h)| h)) {
            return None;
        }
        // It refuses user information holding a raw character it does not
        // take there (`build user`), before it unescapes `build%20user`.
        if authority
            .rsplit_once('@')
            .is_some_and(|(userinfo, _)| !go_url_valid_userinfo(userinfo))
        {
            return None;
        }
        // restic refuses a URL with no path.
        if !tail.starts_with('/') {
            return None;
        }
        // `net/url` unescapes the user, the host, the path and the fragment,
        // and refuses a malformed escape in any of them; it leaves the query
        // as written.
        let (before_fragment, fragment) = tail.split_once('#').unwrap_or((tail, ""));
        let raw_path = before_fragment.split('?').next().unwrap_or_default();
        if [authority, raw_path, fragment]
            .iter()
            .any(|part| go_url_bad_escape(part))
        {
            return None;
        }
        // `net/url` keeps an IPv6 literal as written, and ssh matches its
        // config's `Host` against that spelling: `url::Url` would shorten
        // `[2001:0db8::0005]` to `[2001:db8::5]`.
        let raw_host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let raw_ipv6 = match raw_host.find(']') {
            Some(close) if raw_host.starts_with('[') => Some(&raw_host[..=close]),
            _ => None,
        };
        // `url::Url` refuses an IPv6 zone (`[fe80::1%25eth0]`), which
        // `net/url` decodes: it parses the authority without it.
        // The zone is the `%25` after the last `[`: a user may hold `%25` too.
        let zone_at = authority
            .rfind('[')
            .and_then(|open| authority[open..].find("%25").map(|at| open + at));
        let (authority, _zone) = match zone_at {
            Some(at) => {
                let (before, after) = (&authority[..at], &authority[at + 3..]);
                let (zone, rest) = after.split_once(']')?;
                (
                    format!("{before}]{rest}"),
                    Some(urlencoding::decode(zone).ok()?.into_owned()),
                )
            }
            _ => (authority.to_string(), None),
        };
        let parsed = url::Url::parse(&format!("sftp://{authority}/")).ok()?;
        let host = parsed.host_str().filter(|h| !h.is_empty())?;
        // An `sftp` URL's host stays percent-encoded in `url::Url`; `net/url`
        // decodes it.
        // A zone is only ever inside a bracketed host, which is read as
        // written (`raw_ipv6`).
        let host = match raw_ipv6 {
            Some(raw) => urlencoding::decode(raw).ok()?.into_owned(),
            None => urlencoding::decode(host).ok()?.into_owned(),
        };
        crate::bridge_shared::url_authority_host(&host).ok()?;
        let port = parsed.port().map(u32::from);
        let user = urlencoding::decode(parsed.username()).ok()?.into_owned();
        let path = urlencoding::decode(raw_path).ok()?;
        let path = path.strip_prefix('/').unwrap_or(&path);
        return Some((user, host, port, restic_folder(path)));
    }
    let r = url.strip_prefix("sftp:")?;
    // restic refuses the short form without the `:` before the folder.
    let (authority, path) = r.split_once(':')?;
    let parts: Vec<&str> = authority.splitn(3, '@').collect();
    let (user, host) = match parts.as_slice() {
        [user, at, host] => (format!("{user}@{at}"), *host),
        [user, host] => (user.to_string(), *host),
        _ => (String::new(), authority),
    };
    // A third `@`, a `/` or a `%` stays in what restic gives SSH as the host.
    crate::bridge_shared::url_authority_host(host).ok()?;
    Some((user, host.to_string(), None, restic_folder(path)))
}

pub fn parse_restic_repo(url: &str) -> Option<ResticRepoTarget> {
    // ---- S3 (and S3-compatible endpoints) ----
    if let Some(r) = url.strip_prefix("s3:") {
        // The endpoint is split by hand below: when its user information
        // cannot be told apart from the path (`u:pre/secret@host/bucket`),
        // a part of a password would land in the host, the folder or the
        // bucket, so it is not imported, as the report withholds it.
        if restic_userinfo_is_ambiguous(url) {
            return None;
        }
        // `s3:https://endpoint/bucket` and `s3:http://...` both legal.
        let cleartext = r.starts_with("http://");
        let has_scheme = cleartext || r.starts_with("https://");
        let r = r
            .strip_prefix("https://")
            .or_else(|| r.strip_prefix("http://"))
            .unwrap_or(r);
        let (host, path) = r.split_once('/').unwrap_or((r, ""));
        // restic reads an endpoint URL's host (`url.Host`), without the user
        // information, which it never sends; a bare endpoint holding one is
        // not an endpoint it can reach.
        let host = match host.rsplit_once('@') {
            Some((_, h)) if has_scheme => h,
            Some(_) => return None,
            None => host,
        };
        if host.is_empty() {
            return None;
        }
        let provider_id = crate::bridge_shared::map_s3_provider_from_endpoint(host).to_string();
        // restic reads an endpoint URL's path decoded (`url.Path`), without
        // its query and fragment; a bare endpoint is read as written.
        let path = if has_scheme {
            let raw = path.split(['?', '#']).next().unwrap_or_default();
            urlencoding::decode(raw).ok()?.into_owned()
        } else {
            path.to_string()
        };
        let initial_path = (!path.is_empty()).then_some(path);
        // A cleartext endpoint keeps its scheme in `host` (the S3 connection
        // reads a URL there); a bare host would come back as HTTPS.
        let (host, port) = if cleartext {
            (format!("http://{host}"), 80)
        } else {
            (host.to_string(), 443)
        };
        return Some(("s3", Some(provider_id), host, port, initial_path));
    }

    // ---- Backblaze B2 native (`b2:bucket:path`) ----
    if let Some(r) = url.strip_prefix("b2:") {
        let bucket = r.split(':').next().unwrap_or(r);
        if bucket.is_empty() {
            return None;
        }
        return Some((
            "s3",
            Some("backblaze-b2".to_string()),
            String::new(),
            443,
            Some(bucket.to_string()),
        ));
    }

    // ---- SFTP (`sftp:user@host:/path`, `sftp://user@host:port//path`) ----
    if url.starts_with("sftp:") {
        let (_, host, port, path) = parse_restic_sftp(url)?;
        return Some(("sftp", None, host, port.unwrap_or(0), path));
    }

    // ---- Restic REST server (`rest:https://host/`): not bridgeable ----
    // rest-server speaks restic's own REST backend API, not WebDAV: a WebDAV
    // profile pointed at it cannot list or write anything.
    if url.strip_prefix("rest:").is_some() {
        return None;
    }

    // ---- rclone backend: defer to the rclone importer ----
    if url.strip_prefix("rclone:").is_some() {
        // Caller note: the backend is defined in rclone.conf, not here. v1
        // emits a skipped entry telling the user to run the rclone importer.
        return None;
    }

    // local path / `swift:` / `azure:` / `gs:` -> not bridgeable here.
    None
}

/// Where the authority of a restic `url` starts and ends, and whether it is
/// a URL form (`backend://` or `backend:scheme://`). The backend and its
/// scheme are read only at the start: a `://` inside a password is not one.
fn restic_url_authority(url: &str) -> Option<(usize, usize, bool)> {
    let colon = url.find(':')?;
    let rest = &url[colon + 1..];
    let scheme = rest
        .find("://")
        .filter(|&i| i > 0 && rest[..i].chars().all(|c| c.is_ascii_alphabetic()));
    let (at, url_form) = if rest.starts_with("//") {
        (colon + 3, true)
    } else if let Some(i) = scheme {
        (colon + 1 + i + 3, true)
    } else {
        (colon + 1, false)
    };
    let end = url[at..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| at + i);
    Some((at, end, url_form))
}

/// Whether the user information of a restic `url` cannot be told apart from
/// what follows it: an `@` after the first `/`, `?` or `#`, with a `:`
/// before it, so a password may hold a raw `/` or an `@`
/// (`s3:https://u:pre/secret@host/bucket`). Such an address is withheld
/// from a report and not imported.
fn restic_userinfo_is_ambiguous(url: &str) -> bool {
    let Some((at, end, _)) = restic_url_authority(url) else {
        return false;
    };
    url[end..].contains('@') && {
        let last_at = at + url[at..].rfind('@').unwrap_or_default();
        url[at..last_at].contains(':')
    }
}

/// `url` as a report shows it: without the password of a
/// `scheme://user:password@host` form (a `rest:` server's, an `s3:`
/// endpoint's) or of a backend written without `//`
/// (`s3:user:password@host/bucket`), and without the query and fragment of a
/// URL form, which may carry a token. The user stays, so the result still
/// names the account. The backend and its scheme are read only at the start:
/// a `://` inside a password is not one. When the user information cannot be
/// told apart (an `@` after the first `/`, `?` or `#`, with a `:` before it,
/// so a password may hold a raw `/` or an `@`), the address is withheld.
fn restic_url_without_password(url: &str) -> String {
    let Some((at, end, url_form)) = restic_url_authority(url) else {
        return url.to_string();
    };
    if restic_userinfo_is_ambiguous(url) {
        return format!("{}(address withheld: it may hold a password)", &url[..at]);
    }
    let tail = if url_form {
        url[end..].split(['?', '#']).next().unwrap_or_default()
    } else {
        &url[end..]
    };
    let authority = match url[at..end].rsplit_once('@') {
        Some((userinfo, host)) if userinfo.contains(':') => {
            format!("{}@{host}", userinfo.split(':').next().unwrap_or_default())
        }
        _ => url[at..end].to_string(),
    };
    format!("{}{authority}{tail}", &url[..at])
}

/// Classify a non-bridgeable URL for a precise skipped-reason message.
fn skip_reason_for(url: &str) -> String {
    if url.strip_prefix("rclone:").is_some() {
        return "rclone: backend defined in rclone.conf, import via `aeroftp import rclone`"
            .to_string();
    }
    if url.starts_with("s3:") && restic_userinfo_is_ambiguous(url) {
        return "s3: endpoint with an `@` after its first `/` and a `:` before it, which reads either as a user name and password holding a `/` or as a port or folder followed by an `@` (`host:9000/bucket/user@example.com`); since a password cannot be told apart, no part of it is imported. Without a user name or password in it (restic reads them from AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY), add the profile in AeroFTP by hand".to_string();
    }
    // restic reads the path decoded (`url.Path`); one that decodes to bytes
    // that are not text cannot be a profile's bucket or folder.
    if let Some(r) = url.strip_prefix("s3:").and_then(|r| {
        r.strip_prefix("https://")
            .or_else(|| r.strip_prefix("http://"))
    }) {
        let path = r.split_once('/').map_or("", |(_, path)| path);
        let path = path.split(['?', '#']).next().unwrap_or_default();
        if urlencoding::decode(path).is_err() {
            return "s3: endpoint whose path holds a percent escape that does not decode to text (such as `%FF`), which an AeroFTP profile cannot hold as a bucket or folder".to_string();
        }
    }
    if url.starts_with("s3:") {
        return "s3: endpoint restic cannot reach (no host, or a user name or password in an endpoint written without `https://`)".to_string();
    }
    if url.strip_prefix("rest:").is_some() {
        return "rest: restic REST server protocol, not WebDAV: no AeroFTP transport speaks it"
            .to_string();
    }
    for scheme in ["swift", "azure", "gs"] {
        if url.strip_prefix(&format!("{scheme}:")).is_some() {
            return format!("{scheme} backend not bridgeable / local path");
        }
    }
    // An SFTP repository reaches here only when restic would refuse it or
    // read it differently: the reason names the rules, never the host.
    if url.starts_with("sftp:") {
        return "sftp: repository restic refuses or reads differently from the SFTP connection (a host starting with '-' or holding an escaped ASCII character, a user name holding a raw space or another character restic does not take there, a `%` not followed by two hex digits, a folder starting with '~', no ':' before the folder in the short form, no path in the URL form, or a control character)".to_string();
    }
    "local path / unsupported backend not bridgeable / local path".to_string()
}

// ============ Public result types ============

/// A Restic repo that could not be bridged (non-bridgeable backend, or creds
/// only available as runtime env).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResticSkippedRemote {
    pub name: String,
    pub kind: String,
    pub reason: String,
}

/// Result of bridging a Restic repository URL.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResticImportResult {
    pub servers: Vec<ServerProfileExport>,
    pub skipped: Vec<ResticSkippedRemote>,
    pub source_path: String,
    pub total_remotes: usize,
}

// ============ Default config path: NONE by design ============

/// Restic has no config file. This ALWAYS returns `None`.
///
/// Kept for the common bridge contract surface; the CLI must resolve the repo
/// URL from `--repo`, `RESTIC_REPOSITORY`, or `RESTIC_REPOSITORY_FILE` instead
/// of a per-OS default path. Documented in the module header.
pub fn default_restic_config_path() -> Option<PathBuf> {
    None
}

// ============ Core: URL + injected env -> profile ============

/// Bridge a Restic repository URL into a profile, drawing backend credentials
/// from the injected `env` closure.
///
/// The closure is injected (instead of reading `std::env`) purely for
/// testability: the CLI passes `|k| std::env::var(k).ok()`.
///
/// Credential resolution by transport:
/// - s3  -> username = `AWS_ACCESS_KEY_ID`, credential = `AWS_SECRET_ACCESS_KEY`
/// - b2  -> username = `B2_ACCOUNT_ID`,     credential = `B2_ACCOUNT_KEY`
/// - sftp -> credential `None` (key / ssh-agent auth, never copied)
///
/// When the relevant creds are absent from `env`, the profile is still emitted
/// (the backend is reusable) but `credential = None`,
/// `has_stored_credential = Some(false)`, and a skipped note records that the
/// secret must be re-entered.
pub fn import_restic_repo_url(
    url: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResticImportResult, String> {
    // restic reads `--repo` and `RESTIC_REPOSITORY` as written: a space
    // around the repository is part of it (a folder ending in a space).
    if url.trim().is_empty() {
        return Err("empty Restic repository URL".to_string());
    }

    // The repository as the result reports it, without a password its URL
    // may hold: the result is shown and logged.
    let source_path = restic_url_without_password(url);

    let Some((protocol, provider_id, mut host, mut port, initial_path)) = parse_restic_repo(url)
    else {
        // Not bridgeable: report it as skipped, not as a hard error, so the
        // CLI can surface a precise message and still exit cleanly.
        return Ok(ResticImportResult {
            servers: Vec::new(),
            skipped: vec![ResticSkippedRemote {
                name: "restic-repo".to_string(),
                kind: "restic".to_string(),
                reason: skip_reason_for(url),
            }],
            source_path,
            total_remotes: 1,
        });
    };

    // Resolve credentials from the injected env per transport.
    let (username, credential): (String, Option<String>) = match protocol {
        "s3" if provider_id.as_deref() == Some("backblaze-b2") => (
            env("B2_ACCOUNT_ID").unwrap_or_default(),
            env("B2_ACCOUNT_KEY").filter(|v| !v.is_empty()),
        ),
        "s3" => (
            env("AWS_ACCESS_KEY_ID").unwrap_or_default(),
            env("AWS_SECRET_ACCESS_KEY").filter(|v| !v.is_empty()),
        ),
        // SFTP: key / ssh-agent auth. We never copy key bytes; credential
        // stays None regardless of the environment. The user is set below,
        // with the server ssh connects to.
        _ => (String::new(), None),
    };

    // restic's SFTP backend runs `ssh host [-p port] [-l user] -s sftp`, so
    // the server it reaches is the one ssh reads from the account's ssh
    // config for that host (`HostName`, `Port`, `User`, `IdentityFile`);
    // the repository's own port and user win, as `-p` and `-l` do. AeroFTP
    // dials what the profile holds and reads no ssh config, so the profile
    // holds what ssh resolves; a destination ssh reaches in a way AeroFTP
    // does not (a jump host, a `ProxyCommand`) or that is known only when
    // ssh runs is skipped with the reason.
    let mut key_file = None;
    let username = if protocol == "sftp" {
        let Some((user, _, url_port, _)) = parse_restic_sftp(url) else {
            return Err("restic sftp repository: not read".to_string());
        };
        let alias = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(&host);
        match crate::ssh_config_import::SshDestinations::load().resolve(
            alias,
            (!user.is_empty()).then_some(user.as_str()),
            url_port,
        ) {
            Ok(dest) => {
                host = if dest.host.contains(':') {
                    format!("[{}]", dest.host)
                } else {
                    dest.host
                };
                port = dest.port;
                key_file = dest
                    .options
                    .as_ref()
                    .and_then(|o| o.get("private_key_path"))
                    .and_then(|k| k.as_str())
                    .map(str::to_string);
                dest.username
            }
            Err(reason) => {
                return Ok(ResticImportResult {
                    servers: Vec::new(),
                    skipped: vec![ResticSkippedRemote {
                        name: "restic-repo".to_string(),
                        kind: "restic".to_string(),
                        reason: format!(
                            "sftp: restic opens this repository through ssh, which reads the account's ssh config, and {reason}"
                        ),
                    }],
                    source_path,
                    total_remotes: 1,
                });
            }
        }
    } else {
        username
    };

    // Honest secret note: when the backend would need a secret but the env
    // did not provide one, record that it must be re-entered.
    let mut skipped = Vec::new();
    let needs_secret = matches!(protocol, "s3");
    let has_stored_credential = if credential.is_some() {
        None
    } else if needs_secret {
        skipped.push(ResticSkippedRemote {
            name: "restic-repo".to_string(),
            kind: "restic".to_string(),
            reason: "restic creds are runtime env, re-enter".to_string(),
        });
        tracing::info!(
            "[restic import] '{}' backend creds absent from env: restic creds are runtime env, re-enter",
            restic_url_without_password(url)
        );
        Some(false)
    } else {
        // sftp / non-secret transports: legitimately no stored credential.
        Some(false)
    };

    // options.repo_kind = "restic" (Policy v1: only the marker, no logic).
    let mut opts = crate::bridge_shared::json_map(&[
        ("repo_kind", Some("restic".to_string())),
        ("repo_url", Some(restic_url_without_password(url))),
    ]);
    if let Some(key) = key_file {
        // The key file ssh offers for this host, by path: no key bytes.
        opts.insert(
            "private_key_path".to_string(),
            serde_json::Value::String(key),
        );
    }
    if protocol == "s3" {
        if let Some(bucket) = initial_path.clone() {
            // Mirror the rclone/kopia S3 shape: the bucket lives in options.
            opts.insert("bucket".to_string(), serde_json::Value::String(bucket));
        }
    }

    let id = format!("restic-{}", &crate::bridge_shared::uuid_v4()[..8]);
    let server = ServerProfileExport {
        id,
        name: format!("Restic ({protocol})"),
        host,
        port,
        username,
        protocol: Some(protocol.to_string()),
        initial_path,
        local_initial_path: None,
        color: None,
        last_connected: None,
        options: Some(serde_json::Value::Object(opts)),
        provider_id,
        credential,
        has_stored_credential,
        public_url_base: None,
        ..Default::default()
    };

    Ok(ResticImportResult {
        servers: vec![server],
        skipped,
        source_path,
        total_remotes: 1,
    })
}

/// Read the repository URL from `RESTIC_REPOSITORY` or, failing that, from the
/// file named by `RESTIC_REPOSITORY_FILE` (first line), then bridge it.
pub fn import_restic_from_env(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResticImportResult, String> {
    // restic takes either as written, when it is not empty.
    if let Some(url) = env("RESTIC_REPOSITORY").filter(|v| !v.is_empty()) {
        return import_restic_repo_url(&url, env);
    }
    if let Some(file) = env("RESTIC_REPOSITORY_FILE").filter(|v| !v.is_empty()) {
        return import_restic(Path::new(&file));
    }
    Err(
        "no Restic repository: set RESTIC_REPOSITORY, RESTIC_REPOSITORY_FILE, or pass --repo"
            .to_string(),
    )
}

/// Common contract entrypoint: interpret `path` as a `RESTIC_REPOSITORY_FILE`
/// (its whole content, the white space around it trimmed, as restic reads
/// it: `strings.TrimSpace`) and resolve credentials from the real process
/// environment.
pub fn import_restic(path: &Path) -> Result<ResticImportResult, String> {
    let content =
        std::fs::read_to_string(path).map_err(|e| format!("read RESTIC_REPOSITORY_FILE: {e}"))?;
    let url = content.trim();
    if url.is_empty() {
        return Err("RESTIC_REPOSITORY_FILE is empty".to_string());
    }

    let real_env = |k: &str| std::env::var(k).ok();
    let mut result = import_restic_repo_url(url, &real_env)?;
    // Keep the source pointing at the file, not the URL, for this entrypoint.
    result.source_path = path.display().to_string();
    Ok(result)
}

// ============ Export: Restic's native sourceable env script ============

/// A profile to export as a Restic env script.
///
/// Mirrors `rclone_import::RcloneExportServer`.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResticExportServer {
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

/// Quote a value for safe POSIX `source`-ing inside single quotes.
///
/// Single-quote literals cannot contain a single quote, so the standard shell
/// idiom closes the quote, inserts an escaped quote, and reopens:
/// `'` becomes `'\''`. The result is always safe to `source`.
fn sh_squote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// A `RESTIC_REPOSITORY` value and the credential variables that go with it.
type ResticEnv = (String, Vec<(&'static str, String)>);

/// The `RESTIC_REPOSITORY` value and credential variables for one profile,
/// or why the profile has no Restic form, reading the ssh config for it
/// alone.
#[cfg(test)]
fn restic_repo_for(p: &ResticExportServer, secret: &str) -> Result<ResticEnv, String> {
    restic_repo_with(p, secret, &mut None)
}

/// [`restic_repo_for`] with the account's ssh config read once for a whole
/// export (`ssh`, filled on the first SFTP profile).
fn restic_repo_with(
    p: &ResticExportServer,
    secret: &str,
    ssh: &mut Option<crate::ssh_config_import::SshDestinations>,
) -> Result<ResticEnv, String> {
    let opts = p.options.as_ref().and_then(|v| v.as_object());
    let bucket = opts
        .and_then(|m| m.get("bucket"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| p.initial_path.clone())
        .unwrap_or_default();

    match (p.protocol.as_deref(), p.provider_id.as_deref()) {
        (Some("s3"), id) if crate::bridge_shared::is_native_b2("s3", id) => Ok((
            format!("b2:{bucket}"),
            vec![
                ("B2_ACCOUNT_ID", p.username.clone()),
                ("B2_ACCOUNT_KEY", secret.to_string()),
            ],
        )),
        (Some("s3"), _) => {
            // `s3:<endpoint URL>/<bucket>`: the endpoint the connection uses,
            // never `host` read as a bare name. No endpoint of its own: AWS.
            let endpoint = crate::bridge_shared::resolve_export_endpoint(
                "s3",
                &p.host,
                p.port,
                &p.username,
                p.options.as_ref(),
                p.provider_id.as_deref(),
            )?;
            // restic takes the first path segment as the bucket, so it would
            // open a bucket named after the endpoint's own path.
            if endpoint.as_ref().is_some_and(|ep| !ep.path.is_empty()) {
                return Err("restic cannot preserve an S3 endpoint base path".to_string());
            }
            let base = endpoint
                .map(|ep| ep.base_url())
                .unwrap_or_else(|| "s3.amazonaws.com".to_string());
            let bucket = bucket.trim_matches('/');
            let repo = if bucket.is_empty() {
                format!("s3:{base}")
            } else {
                format!("s3:{base}/{bucket}")
            };
            Ok((
                repo,
                vec![
                    ("AWS_ACCESS_KEY_ID", p.username.clone()),
                    ("AWS_SECRET_ACCESS_KEY", secret.to_string()),
                ],
            ))
        }
        (Some("sftp"), _) => {
            // sftp:user@host:/path (key / agent auth: no secret env). The short
            // form gives ssh no port, so ssh's own config picks it: only a
            // profile with no port (0) takes it. Any port, 22 included, goes
            // in restic's URL form, sftp://user@host:port//path, which restic
            // passes to ssh as `-p`.
            //
            // A repository that starts with `sftp://` is the URL form to
            // restic, so a user starting with `//` goes there too.
            // restic cuts the short form at its first `:` and then splits the
            // user at the `@` (`SplitN(host, "@", 3)`): it reads the profile
            // back only for a user without `:` and with one `@` at most, and a
            // host that is not an IPv6 address. Anything else goes in the URL
            // form, which restic reads with Go's `net/url`: the user and the
            // folder percent-decoded, an IPv6 address in brackets (its zone's
            // `%` written `%25`), `?` and `#` ending the path.
            let path = p.initial_path.clone().unwrap_or_default();
            // Either form gives restic this folder, which it cleans first.
            if restic_refuses_folder(&path) {
                return Err("its folder starts with '~', which restic refuses for an sftp repository (\"fails for most sftp servers\"); use the folder relative to the home without '~', or an absolute one".into());
            }
            if restic_cleans_away_a_name(&path) {
                return Err("its folder holds a '..' after a folder name, which restic removes with that name before it connects while the server follows the name (a link can lead elsewhere), so the two could open different folders; write the folder without '..' and export again".into());
            }
            let host = restic_ssh_host(&p.host)?;
            // restic gives ssh the user as `-l` and the port as `-p`, which
            // ssh refuses outside its rules: the file would never connect.
            if !p.username.is_empty() && !crate::ssh_config_import::ssh_takes_user(&p.username) {
                return Err("its user name holds what ssh refuses in one given on its command line (a leading `-`, a `-` after a space, a `\\` at the end, a control character, or one of ' ` \" ; & < > | ( ) { }), so restic could not connect; correct the profile and export again".into());
            }
            if p.port > 65535 {
                return Err("its port is past 65535, which ssh does not connect to; correct the profile and export again".into());
            }
            // restic runs ssh, which reads the account's ssh config: the
            // short form names no port, the URL form names the profile's.
            ssh.get_or_insert_with(crate::ssh_config_import::SshDestinations::load)
                .reaches_the_profile(
                    &p.host,
                    (!p.username.is_empty()).then_some(p.username.as_str()),
                    (p.port != 0).then_some(p.port),
                )?;
            let short_form = p.port == 0
                && matches!(host, crate::bridge_shared::UrlAuthorityHost::Name(_))
                && !p.username.contains(':')
                && !p.username.starts_with("//")
                && p.username.matches('@').count() <= 1
                && !p
                    .username
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace());
            let repo = match host {
                crate::bridge_shared::UrlAuthorityHost::Name(name) if short_form => {
                    format!("sftp:{}@{}:{}", p.username, name, path)
                }
                host => {
                    let host = match host {
                        // `net/url` refuses an ASCII character outside its
                        // host set (`lab^backup`), escaped or not, so restic
                        // would refuse the URL.
                        crate::bridge_shared::UrlAuthorityHost::Name(name)
                            if name.chars().any(|c| !go_url_host_char(c)) =>
                        {
                            return Err("its host holds a character restic's URL parser refuses in a host (one outside letters, digits and - . _ ~ ! $ & ' ( ) * + , ; = :), and its port or user needs the URL form; correct the profile and export again".into());
                        }
                        crate::bridge_shared::UrlAuthorityHost::Name(name) => name,
                        crate::bridge_shared::UrlAuthorityHost::Ipv6(addr) => {
                            format!("[{}]", addr.replace('%', "%25"))
                        }
                    };
                    let userinfo = if p.username.is_empty() {
                        String::new()
                    } else {
                        format!("{}@", urlencoding::encode(&p.username))
                    };
                    // A profile with no port (0) names none in the URL form
                    // either: restic then gives ssh no `-p`, and ssh's own
                    // config picks the port, as in the short form. Any other
                    // port, 22 included, is written and passed as `-p`.
                    let port = if p.port == 0 {
                        String::new()
                    } else {
                        format!(":{}", p.port)
                    };
                    let folder = path
                        .split('/')
                        .map(|segment| urlencoding::encode(segment).into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    format!("sftp://{userinfo}{host}{port}/{folder}")
                }
            };
            Ok((repo, Vec::new()))
        }
        (Some("webdav"), _) => Err(
            "restic has no WebDAV backend (its `rest:` is the rest-server protocol): \
             reach this server through `rclone:` with the rclone export"
                .to_string(),
        ),
        (other, _) => Err(format!("protocol {other:?} is not a Restic backend")),
    }
}

/// Export the first exportable profile as a sourceable Restic env script.
///
/// Restic connects to exactly ONE repository, so a multi-profile export makes
/// no sense: the first profile with a Restic form is written and every other
/// one is reported as skipped with the reason, so none disappears silently.
/// The emitted file is Restic's native "config" form (a shell script you
/// `source`), written `0600` because it carries secrets. An empty slice is an
/// error.
pub fn export_restic(
    servers: &[ResticExportServer],
    passwords: &HashMap<String, String>,
    out: &Path,
) -> Result<crate::bridge_shared::BridgeExportOutcome, String> {
    if servers.is_empty() {
        return Err("restic export: no profile to export (need at least one)".to_string());
    }

    let mut outcome = crate::bridge_shared::BridgeExportOutcome::default();
    let mut chosen: Option<(&str, ResticEnv)> = None;
    // Read once for the whole export, and only when a profile runs ssh.
    let mut ssh = None;
    for p in servers {
        if let Some((first, _)) = &chosen {
            outcome.skip(
                &p.name,
                format!(
                    "a restic env holds one repository and it went to \"{first}\": \
                     export this profile on its own"
                ),
            );
            continue;
        }
        let secret = crate::bridge_shared::export_secret(passwords, &p.id).unwrap_or("");
        match restic_repo_with(p, secret, &mut ssh) {
            Ok(found) => chosen = Some((p.name.as_str(), found)),
            Err(reason) => outcome.skip(&p.name, reason),
        }
    }
    let Some((_, (repo, env))) = chosen else {
        return Ok(outcome);
    };

    let mut s = String::from("# Restic env, source this file\n");
    s.push_str("# Generated by AeroFTP - https://aeroftp.app\n");
    s.push_str(&format!("export RESTIC_REPOSITORY={}\n", sh_squote(&repo)));
    for (k, v) in &env {
        s.push_str(&format!("export {k}={}\n", sh_squote(v)));
    }

    outcome.exported = 1;
    crate::bridge_shared::write_export(outcome.exported, out, s.as_bytes())?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backblaze_s3_and_native_b2_keep_their_backend_and_credentials() {
        let env = |key: &str| match key {
            "AWS_ACCESS_KEY_ID" => Some("s3-key-id".into()),
            "AWS_SECRET_ACCESS_KEY" => Some("synthetic-s3-secret".into()),
            "B2_ACCOUNT_ID" => Some("native-key-id".into()),
            "B2_ACCOUNT_KEY" => Some("synthetic-native-secret".into()),
            _ => None,
        };
        for (url, provider_id, user, secret, prefix, env_key) in [
            (
                "s3:https://s3.us-west-004.backblazeb2.com/bucket",
                "backblaze",
                "s3-key-id",
                "synthetic-s3-secret",
                "s3:",
                "AWS_ACCESS_KEY_ID",
            ),
            (
                "b2:bucket",
                "backblaze-b2",
                "native-key-id",
                "synthetic-native-secret",
                "b2:",
                "B2_ACCOUNT_ID",
            ),
        ] {
            let imported = import_restic_repo_url(url, &env).unwrap();
            let profile = &imported.servers[0];
            assert_eq!(profile.provider_id.as_deref(), Some(provider_id));
            assert_eq!(profile.username, user);
            assert_eq!(profile.credential.as_deref(), Some(secret));
            let export: ResticExportServer =
                serde_json::from_value(serde_json::to_value(profile).unwrap()).unwrap();
            let (repository, credentials) = restic_repo_for(&export, secret).unwrap();
            assert!(repository.starts_with(prefix), "{repository}");
            assert!(credentials.contains(&(env_key, user.to_string())));
        }
    }

    // ---- parse_restic_repo: every documented scheme ----

    #[test]
    fn parse_s3_bare_endpoint_form() {
        let (proto, pid, host, port, path) =
            parse_restic_repo("s3:s3.amazonaws.com/my-bucket/restic").expect("s3 bare");
        assert_eq!(proto, "s3");
        assert_eq!(pid.as_deref(), Some("amazon-s3"));
        assert_eq!(host, "s3.amazonaws.com");
        assert_eq!(port, 443);
        assert_eq!(path.as_deref(), Some("my-bucket/restic"));
    }

    #[test]
    fn parse_s3_https_endpoint_form() {
        let (proto, pid, host, port, path) =
            parse_restic_repo("s3:https://s3.wasabisys.com/backups").expect("s3 https");
        assert_eq!(proto, "s3");
        assert_eq!(pid.as_deref(), Some("wasabi"));
        assert_eq!(host, "s3.wasabisys.com");
        assert_eq!(port, 443);
        assert_eq!(path.as_deref(), Some("backups"));
    }

    #[test]
    fn parse_b2_form() {
        let (proto, pid, host, port, path) =
            parse_restic_repo("b2:my-bucket:path/to/repo").expect("b2");
        assert_eq!(proto, "s3");
        assert_eq!(pid.as_deref(), Some("backblaze-b2"));
        assert_eq!(host, "");
        assert_eq!(port, 443);
        assert_eq!(path.as_deref(), Some("my-bucket"));
    }

    #[test]
    fn parse_sftp_form_strips_user() {
        let (proto, pid, host, port, path) =
            parse_restic_repo("sftp:backup@nas.example.com:/srv/restic").expect("sftp");
        assert_eq!(proto, "sftp");
        assert!(pid.is_none());
        assert_eq!(host, "nas.example.com");
        // The short form names no port: ssh's config picks it.
        assert_eq!(port, 0);
        assert_eq!(path.as_deref(), Some("/srv/restic"));
    }

    #[test]
    fn parse_rest_form_is_not_webdav() {
        // rest-server speaks restic's REST API, not WebDAV: importing it as a
        // WebDAV profile produced a connection that could not list anything.
        assert!(parse_restic_repo("rest:https://restic.example.com/").is_none());
        assert!(skip_reason_for("rest:https://restic.example.com/").contains("not WebDAV"));
        // A refused SFTP repository says why as SFTP, without the host.
        for url in [
            "sftp:u@-oProxyCommand=id:/srv",
            "sftp://u@nas.example.com:2222",
            "sftp://u@nas%2Eexample.com//srv",
        ] {
            let env = |_: &str| -> Option<String> { None };
            let r = import_restic_repo_url(url, &env).expect("import");
            assert!(r.servers.is_empty(), "{url}");
            let reason = &r.skipped[0].reason;
            assert!(
                reason.starts_with("sftp: repository restic refuses"),
                "{url}: {reason}"
            );
            assert!(
                !reason.contains("ProxyCommand") && !reason.contains("nas"),
                "{reason}"
            );
        }
    }

    #[test]
    fn parse_s3_cleartext_endpoint_keeps_scheme() {
        let (proto, _, host, port, path) =
            parse_restic_repo("s3:http://nas.local:9000/backups").expect("s3");
        assert_eq!(proto, "s3");
        assert_eq!(host, "http://nas.local:9000");
        assert_eq!(port, 80);
        assert_eq!(path.as_deref(), Some("backups"));
    }

    #[test]
    fn parse_rclone_is_none() {
        assert!(parse_restic_repo("rclone:myremote:path/to/repo").is_none());
    }

    #[test]
    fn parse_local_path_is_none() {
        assert!(parse_restic_repo("/var/backups/restic-repo").is_none());
        assert!(parse_restic_repo("/tmp/restic").is_none());
    }

    #[test]
    fn parse_swift_is_none() {
        assert!(parse_restic_repo("swift:my-container:/restic").is_none());
        assert!(parse_restic_repo("azure:container:/restic").is_none());
        assert!(parse_restic_repo("gs:bucket:/restic").is_none());
    }

    // ---- import_restic_repo_url: credential resolution ----

    #[test]
    fn import_s3_with_injected_aws_creds_populates_credential() {
        let env = |k: &str| match k {
            "AWS_ACCESS_KEY_ID" => Some("AKIAEXAMPLE".to_string()),
            "AWS_SECRET_ACCESS_KEY" => Some("supersecret".to_string()),
            _ => None,
        };
        let r = import_restic_repo_url("s3:s3.amazonaws.com/bucket/restic", &env).expect("import");
        assert_eq!(r.servers.len(), 1);
        assert!(r.skipped.is_empty());
        let s = &r.servers[0];
        assert_eq!(s.protocol.as_deref(), Some("s3"));
        assert_eq!(s.username, "AKIAEXAMPLE");
        assert_eq!(s.credential.as_deref(), Some("supersecret"));
        assert!(s.has_stored_credential.is_none());
        // repo_kind marker present (Policy v1).
        let opts = s.options.as_ref().and_then(|v| v.as_object()).unwrap();
        assert_eq!(
            opts.get("repo_kind").and_then(|v| v.as_str()),
            Some("restic")
        );
    }

    #[test]
    fn import_s3_without_creds_skips_with_reason() {
        let env = |_: &str| -> Option<String> { None };
        let r = import_restic_repo_url("s3:s3.amazonaws.com/bucket", &env).expect("import");
        assert_eq!(r.servers.len(), 1, "backend still reusable");
        let s = &r.servers[0];
        assert!(s.credential.is_none());
        assert_eq!(s.has_stored_credential, Some(false));
        assert_eq!(r.skipped.len(), 1);
        assert_eq!(
            r.skipped[0].reason,
            "restic creds are runtime env, re-enter"
        );
    }

    #[test]
    fn import_b2_with_injected_b2_creds() {
        let env = |k: &str| match k {
            "B2_ACCOUNT_ID" => Some("002b2id".to_string()),
            "B2_ACCOUNT_KEY" => Some("K002b2key".to_string()),
            _ => None,
        };
        let r = import_restic_repo_url("b2:my-bucket:path", &env).expect("import");
        let s = &r.servers[0];
        assert_eq!(s.provider_id.as_deref(), Some("backblaze-b2"));
        assert_eq!(s.username, "002b2id");
        assert_eq!(s.credential.as_deref(), Some("K002b2key"));
        assert_eq!(s.initial_path.as_deref(), Some("my-bucket"));
    }

    #[test]
    fn import_sftp_has_no_credential_no_secret_skip() {
        let env = |_: &str| -> Option<String> { None };
        let r =
            import_restic_repo_url("sftp:u@host.example.com:/srv/restic", &env).expect("import");
        let s = &r.servers[0];
        assert_eq!(s.protocol.as_deref(), Some("sftp"));
        assert!(s.credential.is_none());
        assert_eq!(s.has_stored_credential, Some(false));
        // sftp uses key / agent auth: NOT the runtime-env-creds skip reason.
        assert!(r
            .skipped
            .iter()
            .all(|x| x.reason != "restic creds are runtime env, re-enter"));
    }

    #[test]
    fn import_rclone_url_is_skipped_with_chain_hint() {
        let env = |_: &str| -> Option<String> { None };
        let r = import_restic_repo_url("rclone:myremote:bucket/restic", &env).expect("import");
        assert!(r.servers.is_empty());
        assert_eq!(r.skipped.len(), 1);
        assert!(r.skipped[0].reason.contains("aeroftp import rclone"));
    }

    #[test]
    fn import_empty_url_is_error() {
        let env = |_: &str| -> Option<String> { None };
        assert!(import_restic_repo_url("   ", &env).is_err());
    }

    // ---- round-trip: build -> export -> re-parse RESTIC_REPOSITORY ----

    #[test]
    fn import_s3_host_endpoint_survives_preset_resolution() {
        // `s3:<endpoint>/<bucket>` keeps the endpoint only in the host; the
        // inferred `ibm-cos` preset must not swap it for its eu-de default.
        let env = |_: &str| -> Option<String> { None };
        let result = import_restic_repo_url(
            "s3:s3.us-south.cloud-object-storage.appdomain.cloud/bucket/restic",
            &env,
        )
        .expect("import");
        let s = &result.servers[0];
        assert_eq!(s.provider_id.as_deref(), Some("ibm-cos"));
        let profile = serde_json::json!({ "providerId": s.provider_id, "options": s.options });
        let mut extra = HashMap::new();
        crate::profile_loader::apply_profile_options(&mut extra, &profile);
        let endpoint = crate::profile_loader::apply_s3_profile_defaults(
            &mut extra,
            s.provider_id.as_deref(),
            &s.host,
        );
        assert_eq!(
            endpoint.as_deref(),
            Some("s3.us-south.cloud-object-storage.appdomain.cloud")
        );
        assert!(!extra.contains_key("endpoint"));
    }

    #[test]
    fn round_trip_export_then_reparse_is_idempotent() {
        let servers = vec![ResticExportServer {
            id: "prod-s3".to_string(),
            name: "prod-s3".to_string(),
            host: "s3.wasabisys.com".to_string(),
            port: 443,
            username: "AKIAEXAMPLE".to_string(),
            protocol: Some("s3".to_string()),
            options: Some(serde_json::json!({
                "repo_kind": "restic",
                "bucket": "my-bucket/restic"
            })),
            provider_id: Some("wasabi".to_string()),
            initial_path: Some("my-bucket/restic".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("prod-s3".to_string(), "s3secret".to_string());

        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-restic-{}.env",
            &crate::bridge_shared::uuid_v4()[..8]
        ));
        let n = export_restic(&servers, &passwords, &tmp).expect("export");
        assert_eq!(n.exported, 1);
        assert!(n.skipped.is_empty());

        let script = std::fs::read_to_string(&tmp).expect("read script");
        std::fs::remove_file(&tmp).ok();

        // Extract the RESTIC_REPOSITORY value and re-parse it.
        let repo_line = script
            .lines()
            .find(|l| l.starts_with("export RESTIC_REPOSITORY="))
            .expect("RESTIC_REPOSITORY line");
        let raw = repo_line
            .trim_start_matches("export RESTIC_REPOSITORY=")
            .trim_matches('\'');
        let (proto, pid, host, port, _path) =
            parse_restic_repo(raw).expect("re-parse exported repo URL");
        assert_eq!(proto, "s3");
        assert_eq!(pid.as_deref(), Some("wasabi"));
        assert_eq!(host, "s3.wasabisys.com");
        assert_eq!(port, 443);

        // Credential env vars were emitted.
        assert!(script.contains("export AWS_ACCESS_KEY_ID='AKIAEXAMPLE'"));
        assert!(script.contains("export AWS_SECRET_ACCESS_KEY='s3secret'"));
    }

    #[test]
    fn export_empty_slice_is_error() {
        let tmp = std::env::temp_dir().join("aeroftp-test-restic-empty.env");
        let r = export_restic(&[], &HashMap::new(), &tmp);
        assert!(r.is_err());
    }

    // ---- shell escaping: single quote in a secret must stay sourceable ----

    #[test]
    fn export_escapes_single_quote_in_secret() {
        let servers = vec![ResticExportServer {
            id: "tricky".to_string(),
            name: "tricky".to_string(),
            host: "s3.amazonaws.com".to_string(),
            port: 443,
            username: "AKIA'INJECT".to_string(),
            protocol: Some("s3".to_string()),
            options: Some(serde_json::json!({ "bucket": "b" })),
            provider_id: Some("amazon-s3".to_string()),
            initial_path: Some("b".to_string()),
        }];
        let mut passwords = HashMap::new();
        // A secret containing a single quote and a shell metacharacter.
        passwords.insert("tricky".to_string(), "se'cret; rm -rf /".to_string());

        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-restic-quote-{}.env",
            &crate::bridge_shared::uuid_v4()[..8]
        ));
        export_restic(&servers, &passwords, &tmp).expect("export");
        let script = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();

        // The `'` is escaped as the POSIX idiom `'\''`, so the literal value
        // round-trips and nothing can break out of the quoting.
        assert!(
            script.contains(r#"export AWS_SECRET_ACCESS_KEY='se'\''cret; rm -rf /'"#),
            "secret single-quote not escaped safely:\n{script}"
        );
        assert!(
            script.contains(r#"export AWS_ACCESS_KEY_ID='AKIA'\''INJECT'"#),
            "username single-quote not escaped safely:\n{script}"
        );
        // Reconstruct what a POSIX shell would assign and assert it equals the
        // original (the escape is information-preserving, not lossy).
        let decode = |v: &str| v.replace(r"'\''", "'");
        assert_eq!(decode(r#"se'\''cret; rm -rf /"#), "se'cret; rm -rf /");
    }

    #[test]
    fn sh_squote_handles_quote() {
        assert_eq!(sh_squote("abc"), "'abc'");
        assert_eq!(sh_squote("a'b"), r#"'a'\''b'"#);
        assert_eq!(sh_squote(""), "''");
    }

    // ---- default config path is None by design ----

    #[test]
    fn default_config_path_is_always_none() {
        assert!(default_restic_config_path().is_none());
    }

    // ---- import_restic reads a RESTIC_REPOSITORY_FILE ----

    #[test]
    fn import_restic_reads_repository_file_first_line() {
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-restic-repofile-{}",
            &crate::bridge_shared::uuid_v4()[..8]
        ));
        std::fs::write(
            &tmp,
            "\n  sftp:u@restic.example.com:/srv/restic  \n# comment\n",
        )
        .expect("write repo file");
        let r = import_restic(&tmp).expect("import from file");
        std::fs::remove_file(&tmp).ok();
        assert_eq!(r.servers.len(), 1);
        assert_eq!(r.servers[0].protocol.as_deref(), Some("sftp"));
        assert_eq!(r.servers[0].host, "restic.example.com");
        assert_eq!(r.source_path, tmp.display().to_string());
    }

    #[test]
    fn import_from_env_prefers_repository_over_file() {
        let env = |k: &str| match k {
            "RESTIC_REPOSITORY" => Some("sftp:u@host:/srv/restic".to_string()),
            _ => None,
        };
        let r = import_restic_from_env(&env).expect("from env");
        assert_eq!(r.servers[0].protocol.as_deref(), Some("sftp"));
    }

    #[test]
    fn import_from_env_errors_when_nothing_set() {
        let env = |_: &str| -> Option<String> { None };
        assert!(import_restic_from_env(&env).is_err());
    }

    /// Of two profiles of one name (a list saved before names were unique),
    /// the one written is the first, and with its own secret: the map keyed
    /// by name gave it the second one's.
    #[test]
    fn of_two_profiles_of_one_name_the_one_written_has_its_own_secret() {
        let (servers, passwords) = crate::bridge_shared::two_profiles_named_lab::<ResticExportServer>(
            serde_json::json!({"host": "", "port": 443, "username": "AKA", "protocol": "s3", "providerId": "minio", "options": {"endpoint": "https://a.example.com", "bucket": "tests", "region": "us-east-1"}}),
            serde_json::json!({"host": "", "port": 443, "username": "AKB", "protocol": "s3", "providerId": "minio", "options": {"endpoint": "https://b.example.com", "bucket": "tests", "region": "us-east-1"}}),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("restic.sh");
        let outcome = export_restic(&servers, &passwords, &path).unwrap();
        assert_eq!((outcome.exported, outcome.skipped.len()), (1, 1));
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("s3:https://a.example.com/tests"), "{body}");
        assert!(body.contains("AWS_ACCESS_KEY_ID='AKA'"), "{body}");
        assert!(body.contains("AWS_SECRET_ACCESS_KEY='secret-a'"), "{body}");
    }

    /// The SFTP repository restic reads back names the profile's server,
    /// port, user and folder: the short form where restic's cut keeps them,
    /// the URL form otherwise (a `:` in the user, two `@`, another port, an
    /// IPv6 address). A host that would name another server is refused. The
    /// URL form used to come back with its port read as part of the folder.
    /// restic runs ssh, which reads the account's ssh config; AeroFTP
    /// connects to the profile's host and port (22 for none) without it. A
    /// `HostName` or a `Port` that sends ssh elsewhere is not exported, in
    /// either form; a block that changes neither keeps the export.
    #[test]
    fn an_sftp_repository_ssh_sends_elsewhere_is_not_exported() {
        let config = "Host nas.example\n  HostName other.example\n\nHost moved\n  Port 2222\n\nHost same\n  HostName same\n  Port 22\n  User backup\n\nHost hop\n  ProxyJump bastion.example\n";
        let repo = |host: &str, port: u32| {
            let p = ResticExportServer {
                id: "s".into(),
                name: "s".into(),
                host: host.into(),
                port,
                username: "u".into(),
                protocol: Some("sftp".into()),
                options: None,
                provider_id: None,
                initial_path: Some("/srv/restic".into()),
            };
            restic_repo_for(&p, "").map(|(repo, _)| repo)
        };
        crate::ssh_config_import::test_ssh_config::with(config, || {
            for (host, port, to) in [
                ("nas.example", 22, "to other.example on port 22"),
                ("nas.example", 0, "to other.example on port 22"),
                ("moved", 0, "to moved on port 2222"),
            ] {
                let refused = repo(host, port);
                assert!(
                    refused
                        .as_ref()
                        .is_err_and(|e| e.starts_with("the account's ssh config sends ssh for")
                            && e.contains(to)
                            && e.contains("would open another server")),
                    "{host}:{port}: {refused:?}"
                );
            }
            // A jump host: ssh reaches the server another way than the
            // profile, and the reason says so for the exported file.
            let hop = repo("hop", 22);
            assert!(
                hop.as_ref()
                    .is_err_and(|e| e.starts_with("the exported file runs ssh")
                        && e.contains("`ProxyJump`")),
                "{hop:?}"
            );
            for (host, port, written) in [
                ("moved", 2222, "sftp://u@moved:2222//srv/restic"),
                ("moved", 22, "sftp://u@moved:22//srv/restic"),
                ("same", 0, "sftp:u@same:/srv/restic"),
                ("plain.example", 0, "sftp:u@plain.example:/srv/restic"),
                ("Plain.Example", 22, "sftp://u@Plain.Example:22//srv/restic"),
                // ssh matches a `Host` pattern against the host as written
                // (OpenSSH 10.2 `ssh -G NAS.example` skips `Host
                // nas.example`) and connects to it lowercased.
                ("NAS.example", 2222, "sftp://u@NAS.example:2222//srv/restic"),
                ("[2001:db8::7]", 22, "sftp://u@[2001:db8::7]:22//srv/restic"),
            ] {
                assert_eq!(repo(host, port).as_deref(), Ok(written), "{host}:{port}");
            }
        });
    }

    /// The export reads the ssh config once, for its first SFTP profile,
    /// however many it tries, and not at all without one.
    #[test]
    fn a_restic_export_reads_the_ssh_config_once() {
        let loads = || crate::ssh_config_import::test_ssh_config::LOADS.with(|n| n.get());
        let server = |name: &str, host: &str, protocol: &str| ResticExportServer {
            id: name.into(),
            name: name.into(),
            host: host.into(),
            port: 22,
            username: "u".into(),
            protocol: Some(protocol.into()),
            options: None,
            provider_id: None,
            initial_path: Some("/srv/restic".into()),
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("restic.env");
        let servers = [
            server("a", "nas.example", "sftp"),
            server("b", "nas.example", "sftp"),
            server("c", "plain.example", "sftp"),
        ];
        let before = loads();
        let outcome = crate::ssh_config_import::test_ssh_config::with(
            "Host nas.example\n  HostName other.example\n",
            || export_restic(&servers, &HashMap::new(), &out).unwrap(),
        );
        assert_eq!(loads() - before, 1);
        assert_eq!(outcome.exported, 1);
        assert_eq!(
            outcome.skipped.len(),
            2,
            "{:?}",
            outcome
                .skipped
                .iter()
                .map(|s| &s.reason)
                .collect::<Vec<_>>()
        );
        let before = loads();
        export_restic(
            &[server("s", "s3.example.com", "s3")],
            &HashMap::new(),
            &out,
        )
        .unwrap();
        assert_eq!(loads(), before);
    }

    #[test]
    fn an_sftp_repository_names_the_server_the_profile_names() {
        let repo = |host: &str, port: u32, user: &str, folder: &str| {
            let p = ResticExportServer {
                id: "s".into(),
                name: "s".into(),
                host: host.into(),
                port,
                username: user.into(),
                protocol: Some("sftp".into()),
                options: None,
                provider_id: None,
                initial_path: Some(folder.into()),
            };
            restic_repo_for(&p, "").map(|(repo, _)| repo)
        };
        // restic gives the host to `ssh` as its first argument: one that
        // starts with `-` is an ssh option, in either form, and a repository
        // naming one is not imported.
        for port in [22, 0, 2222] {
            let refused = repo("-oProxyCommand=id", port, "u", "/srv/restic");
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|e| e.starts_with("its host holds a leading '-'")),
                "{port}: {refused:?}"
            );
        }
        for url in [
            "sftp:u@-oProxyCommand=id:/srv/restic",
            "sftp:-oProxyCommand=id:/srv/restic",
            "sftp://u@-oProxyCommand=id//srv/restic",
            "sftp://u@-oProxyCommand=id:2222//srv/restic",
        ] {
            assert!(parse_restic_sftp(url).is_none(), "{url}");
        }
        assert!(parse_restic_sftp("sftp:u@nas-1.example:/srv/restic").is_some());
        // restic refuses a folder that, cleaned, starts with `~`, in either
        // form; `/~archive` is a folder it opens.
        for port in [22, 2222] {
            let refused = repo("nas.example.com", port, "u", "~archive");
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|e| e.contains("starts with '~'")),
                "{port}: {refused:?}"
            );
            assert!(repo("nas.example.com", port, "u", "/~archive").is_ok());
        }
        for url in [
            "sftp:u@nas.example.com:~archive",
            "sftp:u@nas.example.com:./~archive",
            "sftp://u@nas.example.com/~archive",
        ] {
            assert!(parse_restic_sftp(url).is_none(), "{url}");
        }
        assert!(parse_restic_sftp("sftp://u@nas.example.com//~archive").is_some());
        // restic keeps `../repo` relative to the SSH session's start folder;
        // the SFTP connection reads the imported folder from the login
        // folder too, so both open the home's sibling.
        let (_, _, _, folder) = parse_restic_sftp("sftp://u@nas.example.com/../repo").unwrap();
        assert_eq!(folder.as_deref(), Some("../repo"));
        assert_eq!(
            crate::providers::sftp::resolve_start_dir("/home/u", folder.as_deref()),
            "/home/u/../repo"
        );
        // A raw control character makes no URL to Go's `net/url`, and
        // neither does a host escape of an ASCII byte; a non-ASCII escape
        // and a `%25` zone are hosts to it.
        assert!(parse_restic_sftp("sftp://u@nas.exam\tple.com//srv").is_none());
        for url in [
            "sftp://u@nas%2Eexample.com//srv",
            "sftp://u@nas%2eexample.com:2222//srv",
            "sftp://a%40b@nas%41.example//srv",
        ] {
            assert!(parse_restic_sftp(url).is_none(), "{url}");
        }
        for url in [
            "sftp://a%40b@b%C3%BCro.example//srv",
            "sftp://u@[fe80::1%25eth0]:22//srv",
        ] {
            assert!(parse_restic_sftp(url).is_some(), "{url}");
        }
        // restic cleans `/a/link/../repo` to `/a/repo`, the server follows
        // `link`: such a folder is not exported. A leading `..` names no
        // folder and is.
        for folder in ["/a/link/../repo", "a/../../r", "/srv/./x/.."] {
            let refused = repo("nas.example.com", 2222, "u", folder);
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|e| e.starts_with("its folder holds a '..'")),
                "{folder}: {refused:?}"
            );
        }
        for folder in ["../repo", "../../r", "/../x", "/srv/./restic"] {
            assert!(
                repo("nas.example.com", 2222, "u", folder).is_ok(),
                "{folder}"
            );
        }
        assert!(parse_restic_sftp("sftp://u@nas.example.com//srv").is_some());
        for (host, port, user, folder, form) in [
            (
                "nas.example.com",
                22,
                "backup",
                "/srv/restic",
                "sftp://backup@nas.example.com:22/",
            ),
            (
                "nas.example.com",
                0,
                "backup",
                "/srv/restic",
                "sftp:backup@nas.example.com:/srv/restic",
            ),
            (
                "nas.example.com",
                0,
                "web@example.com",
                "/srv/restic",
                "sftp:web@",
            ),
            (
                "nas.example.com",
                2222,
                "backup",
                "/srv/restic",
                "sftp://backup@",
            ),
            ("nas.example.com", 22, "a:b", "/srv/restic", "sftp://a%3Ab@"),
            (
                "nas.example.com",
                22,
                "a@b@c",
                "/srv/restic",
                "sftp://a%40b%40c@",
            ),
            ("nas.example.com", 2222, "u", "/50% off/c#1?", "sftp://u@"),
            ("::1", 22, "u", "/srv/restic", "sftp://u@[::1]:22/"),
            (
                "[2001:db8::1]",
                2200,
                "u",
                "srv",
                "sftp://u@[2001:db8::1]:2200/",
            ),
            // No port: none in the URL form either, so restic gives ssh no
            // `-p` and ssh's config picks it, as for the short form.
            (
                "2001:db8::1",
                0,
                "u",
                "/srv/restic",
                "sftp://u@[2001:db8::1]//srv",
            ),
            (
                "nas.example.com",
                0,
                "a:b",
                "/srv/restic",
                "sftp://a%3Ab@nas.example.com//srv",
            ),
        ] {
            let url = repo(host, port, user, folder).unwrap();
            assert!(url.starts_with(form), "{url}");
            let port = (port != 0).then_some(port);
            let host = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.to_string()
            };
            assert_eq!(
                parse_restic_sftp(&url),
                Some((user.to_string(), host, port, Some(folder.to_string()))),
                "{url}"
            );
        }
        let scoped = repo("fe80::1%eth0", 22, "u", "/r").unwrap();
        assert!(
            scoped.starts_with("sftp://u@[fe80::1%25eth0]:22/"),
            "{scoped}"
        );
        assert_eq!(
            parse_restic_sftp(&scoped),
            Some((
                "u".to_string(),
                "[fe80::1%eth0]".to_string(),
                Some(22),
                Some("/r".to_string())
            ))
        );
        // `net/url` decodes the host; restic refuses a repository without
        // the folder delimiter; `/` and `/.` are both the home folder.
        assert_eq!(
            parse_restic_sftp("sftp://u@b%C3%BCro.example:2222//srv").map(|r| r.1),
            Some("b\u{fc}ro.example".to_string())
        );
        let zoned = repo("fe80::1%eth0", 22, "50%", "/r").unwrap();
        assert_eq!(
            parse_restic_sftp(&zoned).map(|r| (r.0, r.1)),
            Some(("50%".to_string(), "[fe80::1%eth0]".to_string())),
            "{zoned}"
        );
        for url in [
            "sftp://u@nas.example.com:2222",
            "sftp:u@nas.example.com",
            "sftp:u@a@b@evil.example:/srv",
            "sftp:u@h/x:/srv",
            "sftp://u@evil%40x.example//srv",
        ] {
            assert_eq!(parse_restic_sftp(url), None, "{url}");
        }
        for url in [
            "sftp://u@nas.example.com/",
            "sftp://u@nas.example.com/.",
            "sftp:u@nas.example.com:",
            "sftp:u@nas.example.com:.",
        ] {
            assert_eq!(parse_restic_sftp(url).map(|r| r.3), Some(None), "{url}");
        }
        assert!(repo("", 22, "u", "/r")
            .unwrap_err()
            .starts_with("its host is empty"));
        for host in [
            "good.example@evil.example",
            "evil.example/x",
            "h.example:2222",
            "h.example?x",
            "h.example#x",
            "[evil]h",
            "h%2eexample",
        ] {
            let reason = repo(host, 22, "u", "/r").unwrap_err();
            assert!(reason.starts_with("its host holds"), "{host}: {reason}");
        }
        // `net/url` keeps dot segments and restic's `path.Clean` resolves
        // them, and so does the import.
        for (url, folder) in [
            ("sftp://u@nas.example.com/../repo", "../repo"),
            ("sftp://u@nas.example.com:2222//a/./b/../c?x#y", "/a/c"),
            ("sftp://u@nas.example.com//a/link/../repo", "/a/repo"),
            ("sftp:u@nas.example.com:/srv//restic/./", "/srv/restic"),
            ("sftp:u@nas.example.com:a/../../r", "../r"),
            ("sftp://u@nas.example.com//../x", "/x"),
        ] {
            assert_eq!(
                parse_restic_sftp(url).map(|r| r.3),
                Some(Some(folder.to_string())),
                "{url}"
            );
        }
        // A user starting with `//` would make the short form read as the
        // URL form, another user and folder: it goes in the URL form.
        let url = repo("nas.example.com", 22, "//backup", "/srv/restic").unwrap();
        assert!(url.starts_with("sftp://%2F%2Fbackup@"), "{url}");
        assert_eq!(
            parse_restic_sftp(&url),
            Some((
                "//backup".to_string(),
                "nas.example.com".to_string(),
                Some(22),
                Some("/srv/restic".to_string())
            ))
        );
        // The import keeps the user it reads.
        let env = |_: &str| -> Option<String> { None };
        let r = import_restic_repo_url("sftp://a%3Ab@nas.example.com:2222//srv/restic", &env)
            .expect("import");
        let s = &r.servers[0];
        assert_eq!(s.username, "a:b");
        assert_eq!(s.host, "nas.example.com");
        assert_eq!(s.port, 2222);
        assert_eq!(s.initial_path.as_deref(), Some("/srv/restic"));
        // A port 22 written is exported as written: restic passes it as
        // `-p 22`, over the port ssh's config sets.
        assert!(repo("2001:db8::1", 22, "u", "/srv/restic")
            .unwrap()
            .starts_with("sftp://u@[2001:db8::1]:22//srv"));
    }

    /// `net/url` refuses a `%` not followed by two hex digits in the user,
    /// the host, the path and the fragment ("invalid URL escape"), and
    /// leaves the query as written; `%25` is a literal `%`.
    #[test]
    fn a_malformed_escape_is_refused_as_restic_refuses_it() {
        for url in [
            "sftp://u@nas.example.com:2222//srv/repo%ZZ",
            "sftp://u@nas.example.com:2222//srv/repo%2",
            "sftp://u@nas.example.com:2222//srv/repo%",
            "sftp://u%ZZ@nas.example.com//srv/repo",
            "sftp://u@nas%ZZ.example.com//srv/repo",
            "sftp://u@nas.example.com//srv/repo#a%ZZ",
        ] {
            assert_eq!(parse_restic_sftp(url), None, "{url}");
        }
        assert_eq!(
            parse_restic_sftp("sftp://u@nas.example.com:2222//srv/repo%25ZZ").map(|r| r.3),
            Some(Some("/srv/repo%ZZ".to_string()))
        );
        assert_eq!(
            parse_restic_sftp("sftp://u@nas.example.com//srv/repo?a%ZZ").map(|r| r.3),
            Some(Some("/srv/repo".to_string()))
        );
    }

    /// restic runs `ssh host [-p port] [-l user] -s sftp`: the server is the
    /// one ssh reads from the account's ssh config, and a port or a user the
    /// repository names wins, as `-p` and `-l` do.
    #[test]
    fn an_sftp_repository_opens_the_server_ssh_connects_to() {
        let env = |_: &str| -> Option<String> { None };
        let import = |url: &str| import_restic_repo_url(url, &env).expect("import");
        let config = "Host nas\n  HostName 10.0.0.5\n  Port 2222\n  User backup\n  IdentityFile /k/id_nas\n\nHost hop\n  HostName inner.example\n  ProxyJump bastion.example\n\nHost v6\n  HostName 2001:db8::7\n";
        crate::ssh_config_import::test_ssh_config::with(config, || {
            for (url, port, user) in [
                ("sftp:nas:/srv/restic", 2222, "backup"),
                ("sftp://nas//srv/restic", 2222, "backup"),
                ("sftp:u@nas:/srv/restic", 2222, "u"),
                ("sftp://u@nas:22//srv/restic", 22, "u"),
                ("sftp://nas:2200//srv/restic", 2200, "backup"),
            ] {
                let r = import(url);
                let s = &r.servers[0];
                assert_eq!(
                    (s.host.as_str(), s.port, s.username.as_str()),
                    ("10.0.0.5", port, user),
                    "{url}"
                );
                assert_eq!(
                    s.options.as_ref().unwrap()["private_key_path"],
                    "/k/id_nas",
                    "{url}"
                );
                assert_eq!(s.initial_path.as_deref(), Some("/srv/restic"), "{url}");
            }
            // An IPv6 host name is bracketed, as the import writes one.
            let r = import("sftp:u@v6:/srv");
            assert_eq!(
                (r.servers[0].host.as_str(), r.servers[0].port),
                ("[2001:db8::7]", 22)
            );
            // A jump host AeroFTP does not open: skipped, with the reason.
            let r = import("sftp:u@hop:/srv/restic");
            assert!(r.servers.is_empty());
            assert!(
                r.skipped[0]
                    .reason
                    .starts_with("sftp: restic opens this repository through ssh")
                    && r.skipped[0].reason.contains("jump host"),
                "{}",
                r.skipped[0].reason
            );
            // A host the file does not name: as written, on port 22.
            let r = import("sftp:u@other.example:/srv");
            assert_eq!(
                (r.servers[0].host.as_str(), r.servers[0].port),
                ("other.example", 22)
            );
        });
        // With no ssh config, port 22.
        let r = import("sftp:u@nas.example.com:/srv");
        assert_eq!(
            (r.servers[0].host.as_str(), r.servers[0].port),
            ("nas.example.com", 22)
        );
        assert!(r.servers[0]
            .options
            .as_ref()
            .unwrap()
            .get("private_key_path")
            .is_none());
    }

    /// The result is shown and logged: a password a repository URL holds
    /// (a `rest:` server's) is in no part of it, skipped or imported.
    #[test]
    fn a_password_in_the_repository_url_is_in_no_part_of_the_result() {
        let env = |_: &str| -> Option<String> { None };
        for url in [
            "sftp://u:synthpw77@nas.example.com:2222//srv/restic",
            "rest:https://u:synthpw77@restic.example.com/repo",
            "sftp://u:synthpw77@hop//srv/restic",
            "sftp://u:synthpw77@nas.example.com:2222",
            "sftp://u:synthpw77@nas.example.com",
        ] {
            let r = crate::ssh_config_import::test_ssh_config::with(
                "Host hop\n  ProxyJump bastion.example\n",
                || import_restic_repo_url(url, &env).unwrap(),
            );
            let all = serde_json::to_string(&r).unwrap();
            assert!(!all.contains("synthpw77"), "{all}");
            assert!(r.source_path.contains("u@"), "{}", r.source_path);
        }
        assert_eq!(
            restic_url_without_password("rest:https://u:p@h.example:8000/r?x#y"),
            "rest:https://u@h.example:8000/r"
        );
        assert_eq!(
            restic_url_without_password("sftp:u@h.example:/srv"),
            "sftp:u@h.example:/srv"
        );
        // A password with a raw `/`, `?`, `#` or `@`: where the user
        // information ends cannot be told, so the URL is withheld, in the
        // result and its log.
        for url in [
            "rest:https://u:syn/thpw77@h.example/r",
            "rest:https://u:syn#thpw77@h.example/r",
            "rest:https://u:syn?thpw77@h.example/r",
            "rest:https://u:syn@th/pw77@h.example/r",
        ] {
            assert!(
                restic_url_without_password(url)
                    .ends_with("(address withheld: it may hold a password)"),
                "{url}"
            );
            let r = import_restic_repo_url(url, &env).unwrap();
            let all = serde_json::to_string(&r).unwrap();
            assert!(!all.contains("pw77"), "{all}");
        }
        // An `@` in the path with no `:` before it holds no password.
        assert_eq!(
            restic_url_without_password("rest:https://h.example/r@x"),
            "rest:https://h.example/r@x"
        );
        // A backend written without `//` loses its password too.
        assert_eq!(
            restic_url_without_password("s3:u:synthpw77@h.example/b"),
            "s3:u@h.example/b"
        );
    }

    /// restic reads an S3 endpoint URL's host without its user information
    /// (`url.Host`), so the profile does too, and nothing of a password in it
    /// reaches the result; a bare endpoint with one is not reachable.
    #[test]
    fn an_s3_endpoint_keeps_no_user_information() {
        let env = |_: &str| -> Option<String> { None };
        let r = import_restic_repo_url("s3:https://user:synthpw77@storage.example/bucket", &env)
            .unwrap();
        assert_eq!(r.servers[0].host, "storage.example");
        let all = serde_json::to_string(&r).unwrap();
        assert!(!all.contains("synthpw77"), "{all}");
        let r = import_restic_repo_url("s3:u:synthpw77@storage.example/bucket", &env).unwrap();
        assert!(r.servers.is_empty());
        assert!(r.skipped[0]
            .reason
            .starts_with("s3: endpoint restic cannot reach"));
        let all = serde_json::to_string(&r).unwrap();
        assert!(!all.contains("synthpw77"), "{all}");
        // A password holding a `/`: split at that `/`, its tail would be
        // the folder and the bucket. No part of it is imported.
        for url in [
            "s3:https://u:pre/synthpw77@storage.example/bucket",
            "s3:u:pre/synthpw77@storage.example/bucket",
            "s3:https://u:pre?synthpw77@storage.example/bucket",
        ] {
            let r = import_restic_repo_url(url, &env).unwrap();
            assert!(r.servers.is_empty(), "{url}");
            assert!(
                r.skipped[0].reason.starts_with(
                    "s3: endpoint with an `@` after its first `/` and a `:` before it"
                ),
                "{url}: {}",
                r.skipped[0].reason
            );
            let all = serde_json::to_string(&r).unwrap();
            assert!(!all.contains("synthpw77"), "{all}");
        }
        // The same shape with no password in it (a port, then an `@` in the
        // folder) cannot be told apart either: the reason names both
        // readings. An `@` with no `:` before it holds no password.
        let r = import_restic_repo_url("s3:http://minio.local:9000/backups/user@example.com", &env)
            .unwrap();
        assert!(r.servers.is_empty());
        assert!(
            r.skipped[0]
                .reason
                .contains("host:9000/bucket/user@example.com"),
            "{}",
            r.skipped[0].reason
        );
        let r = import_restic_repo_url("s3:https://storage.example/backups/user@example.com", &env)
            .unwrap();
        assert_eq!(r.servers[0].host, "storage.example");
        // A path that decodes to bytes that are not text has its own reason.
        let r = import_restic_repo_url("s3:https://storage.example/b%FFx", &env).unwrap();
        assert!(r.servers.is_empty());
        assert!(
            r.skipped[0].reason.contains("does not decode to text"),
            "{}",
            r.skipped[0].reason
        );
        let r = import_restic_repo_url("s3:https://storage.example/bucket", &env).unwrap();
        assert_eq!(r.servers[0].host, "storage.example");
        assert_eq!(r.servers[0].initial_path.as_deref(), Some("bucket"));
    }

    /// ssh matches its config's `Host` against the IPv6 literal as restic
    /// gives it, spelled as written: `[2001:0db8::0005]` is not shortened.
    #[test]
    fn an_ipv6_repository_keeps_the_spelling_ssh_matches() {
        let env = |_: &str| -> Option<String> { None };
        let r = crate::ssh_config_import::test_ssh_config::with(
            "Host 2001:0db8::0005\n  Port 2222\n",
            || import_restic_repo_url("sftp://u@[2001:0db8::0005]//srv/restic", &env).unwrap(),
        );
        assert_eq!(
            r.servers[0].port,
            2222,
            "{}",
            r.skipped
                .iter()
                .map(|s| s.reason.as_str())
                .collect::<Vec<_>>()
                .join(" | ")
        );
        assert_eq!(
            parse_restic_sftp("sftp://u@[2001:0db8::0005]//r")
                .unwrap()
                .1,
            "[2001:0db8::0005]"
        );
    }

    /// restic reads an S3 endpoint URL's path decoded and without its query
    /// and fragment, which the report leaves out too; a `://` inside a
    /// password is not the backend's scheme.
    #[test]
    fn an_s3_endpoint_path_is_read_as_restic_reads_it() {
        let env = |_: &str| -> Option<String> { None };
        for (url, bucket) in [
            (
                "s3:https://storage.example/my%20bucket/restic",
                "my bucket/restic",
            ),
            (
                "s3:https://storage.example/bucket?token=synthtok77#frag",
                "bucket",
            ),
            ("s3:https://storage.example/bucket", "bucket"),
        ] {
            let r = import_restic_repo_url(url, &env).unwrap();
            assert_eq!(r.servers[0].initial_path.as_deref(), Some(bucket), "{url}");
            let all = serde_json::to_string(&r).unwrap();
            assert!(!all.contains("synthtok77"), "{all}");
        }
        assert_eq!(
            restic_url_without_password("s3:u:pa://synthpw77@h.example/b"),
            "s3:(address withheld: it may hold a password)"
        );
        let r = import_restic_repo_url("rest:https://u:pa://synthpw77@h.example/r", &env).unwrap();
        let all = serde_json::to_string(&r).unwrap();
        assert!(!all.contains("synthpw77"), "{all}");
    }

    /// Go's `net/url` refuses user information holding a raw space before it
    /// unescapes it; the escaped form is the user `build user`.
    #[test]
    fn a_raw_space_in_the_sftp_user_is_refused_as_restic_refuses_it() {
        let env = |_: &str| -> Option<String> { None };
        for url in [
            "sftp://build user@nas.example//repo",
            "sftp://b\u{e9}a@nas.example//repo",
            "sftp://a\"b@nas.example//repo",
        ] {
            let r = import_restic_repo_url(url, &env).unwrap();
            assert!(r.servers.is_empty(), "{url}");
        }
        let r = import_restic_repo_url("sftp://build%20user@nas.example//repo", &env).unwrap();
        assert_eq!(r.servers[0].username, "build user");
        assert!(go_url_valid_userinfo("u:p%40ss;!$&'()*+,=~-._@x"));
    }

    /// restic reads `--repo` and `RESTIC_REPOSITORY` as written, and the
    /// repository file's whole content with the space around it trimmed.
    #[test]
    fn the_repository_is_read_with_the_spaces_restic_keeps() {
        let env = |_: &str| -> Option<String> { None };
        let r = import_restic_repo_url("sftp:u@nas.example.com:/srv/repo ", &env).unwrap();
        assert_eq!(r.servers[0].initial_path.as_deref(), Some("/srv/repo "));
        let from_env = |k: &str| match k {
            "RESTIC_REPOSITORY" => Some("sftp:u@nas.example.com:/srv/repo ".to_string()),
            _ => None,
        };
        let r = import_restic_from_env(&from_env).unwrap();
        assert_eq!(r.servers[0].initial_path.as_deref(), Some("/srv/repo "));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("repo");
        std::fs::write(&file, "  sftp:u@nas.example.com:/srv/repo \n").unwrap();
        let r = import_restic(&file).unwrap();
        assert_eq!(r.servers[0].initial_path.as_deref(), Some("/srv/repo"));
        // restic trims the whole file, not its first line: a second line
        // is part of the repository it opens.
        std::fs::write(&file, "sftp:u@nas.example.com:/srv/repo\n# c\n").unwrap();
        let r = import_restic(&file).unwrap();
        assert_eq!(r.servers[0].initial_path.as_deref(), Some("/srv/repo\n# c"));
    }

    /// restic gives ssh the host, `-l` and `-p` on its command line: what
    /// ssh refuses there is never exported, nor imported.
    #[test]
    fn what_ssh_refuses_on_its_command_line_is_not_a_repository() {
        let repo = |host: &str, port: u32, user: &str| {
            restic_repo_for(
                &ResticExportServer {
                    id: String::new(),
                    name: "r".into(),
                    host: host.into(),
                    port,
                    username: user.into(),
                    protocol: Some("sftp".into()),
                    options: None,
                    provider_id: None,
                    initial_path: Some("/srv/restic".into()),
                },
                "",
            )
            .map(|env| env.0)
        };
        for (host, port, user, why) in [
            ("nas,backup", 22, "u", "its host holds"),
            ("nas", 22, "-backup", "its user name holds"),
            ("nas", 0, "a -b", "its user name holds"),
            ("nas", 65536, "u", "its port is past 65535"),
        ] {
            let reason = repo(host, port, user).unwrap_err();
            assert!(reason.starts_with(why), "{host} {port} {user}: {reason}");
        }
        assert!(repo("nas", 65535, "u").is_ok());
        // `net/url` refuses `^` in a host: the URL form a port needs has no
        // repository for it, the short form keeps it as ssh reads it.
        let reason = repo("lab^backup", 22, "u").unwrap_err();
        assert!(
            reason.starts_with("its host holds a character restic's URL parser refuses"),
            "{reason}"
        );
        assert_eq!(
            repo("lab^backup", 0, "u").unwrap(),
            "sftp:u@lab^backup:/srv/restic"
        );
        let env = |_: &str| -> Option<String> { None };
        for url in [
            "sftp://u@nas.example.com:0//srv",
            "sftp://-backup@nas.example.com//srv",
            "sftp:u@nas%2Cbackup:/srv",
        ] {
            let r = import_restic_repo_url(url, &env).unwrap();
            assert!(r.servers.is_empty(), "{url}");
        }
    }
}
