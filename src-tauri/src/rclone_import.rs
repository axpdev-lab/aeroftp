// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Import server profiles from rclone configuration files.
//!
//! Parses `rclone.conf` (INI format), maps rclone backend types to AeroFTP
//! ProviderType, and de-obfuscates rclone "obscured" passwords (AES-256-CTR
//! with a well-known key: NOT real encryption).
//!
//! Imported credentials are stored in our AES-256-GCM vault, upgrading security
//! from rclone's reversible obfuscation to proper authenticated encryption.

// Public: it is the element type of `RcloneImportResult::servers`.
pub use crate::profile_export::ServerProfileExport;
use crate::util::endpoint_stays_on_this_machine;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

// ============ rclone obscure: AES-256-CTR with published key ============
// Source: https://github.com/rclone/rclone/blob/master/fs/config/obscure/obscure.go
// This is NOT encryption: the key is public. We reveal it to store in our vault.

const RCLONE_CRYPT_KEY: [u8; 32] = [
    0x9c, 0x93, 0x5b, 0x48, 0x73, 0x0a, 0x55, 0x4d, 0x6b, 0xfd, 0x7c, 0x63, 0xc8, 0x86, 0xa9, 0x2b,
    0xd3, 0x90, 0x19, 0x8e, 0xb8, 0x12, 0x8a, 0xfb, 0xf4, 0xde, 0x16, 0x2b, 0x8b, 0x95, 0xf6, 0x38,
];

/// AES-256-CTR with rclone's published key over `IV (16 bytes) || ciphertext`,
/// the bytes an obscured value decodes to.
fn decrypt_obscured(bytes: &[u8]) -> Result<Vec<u8>, String> {
    use aes::cipher::{KeyIvInit, StreamCipher};

    if bytes.len() < 16 {
        return Err("obscured value too short (need at least 16-byte IV)".into());
    }
    let iv = &bytes[..16];
    let mut buf = bytes[16..].to_vec();

    type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;
    let mut cipher = Aes256Ctr::new((&RCLONE_CRYPT_KEY).into(), iv.into());
    cipher.apply_keystream(&mut buf);
    Ok(buf)
}

/// Reveal an rclone-obscured value: base64url(IV_16bytes || AES-256-CTR(plaintext)).
///
/// rclone only ever writes raw URL-safe base64 (`obscure.Obscure`, v1.75.1).
/// The retry in the standard alphabet is not a form rclone produces: it is
/// AeroFTP's own leniency, kept for `rclone_crypt`, the caller that still
/// accepts a value typed by hand. The importer reads `IsPassword` fields with
/// [`reveal_rclone_password`], which does not retry.
pub(crate) fn reveal_obscured(obscured: &str) -> Result<String, String> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let ciphertext = URL_SAFE_NO_PAD
        .decode(obscured)
        .or_else(|_| {
            use base64::engine::general_purpose::STANDARD;
            STANDARD.decode(obscured)
        })
        .map_err(|e| format!("base64 decode: {}", e))?;
    String::from_utf8(decrypt_obscured(&ciphertext)?)
        .map_err(|e| format!("UTF-8 decode after reveal: {}", e))
}

/// Reveal an rclone `IsPassword` value the way rclone's `obscure.Reveal` does
/// (v1.75.1): raw URL-safe base64 without padding, with the discarded low bits
/// of the last symbol ignored as Go's `RawURLEncoding` ignores them, no retry
/// in the standard alphabet and no plaintext fallback. One difference is left:
/// rclone returns the decrypted bytes as they are, while this requires UTF-8,
/// since the secret becomes a `String`; a value rclone obscured from typed text
/// always is. rclone only ever writes these fields obscured and cannot use one
/// that does not reveal, so a failure here means the remote carries no usable
/// password, not that the value is the password.
pub(crate) fn reveal_rclone_password(value: &str) -> Result<String, String> {
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    use base64::Engine;

    const RCLONE_REVEAL_BASE64: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::RequireNone),
    );
    // The decoder's own error names the offending character and its offset,
    // which for a plaintext password is a piece of the password: keep it out
    // of a message that reaches the log and the import report.
    let bytes = RCLONE_REVEAL_BASE64
        .decode(value)
        .map_err(|_| "not raw URL-safe base64".to_string())?;
    String::from_utf8(decrypt_obscured(&bytes)?)
        .map_err(|_| "it reveals to bytes that are not UTF-8".to_string())
}

/// [`reveal_rclone_password`] for a value exactly as rclone writes one: raw
/// URL-safe base64 whose discarded low bits are zero, as `obscure.Obscure`
/// always leaves them. A probe for "could rclone have written this?": the
/// lenient decoder also accepts values rclone never produces (about one
/// 26-character string in twenty), which a probe must not count.
pub(crate) fn reveal_canonical_rclone(value: &str) -> Result<String, String> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| "not canonical raw URL-safe base64".to_string())?;
    String::from_utf8(decrypt_obscured(&bytes)?)
        .map_err(|_| "it reveals to bytes that are not UTF-8".to_string())
}

/// What an rclone `IsPassword` field of a remote holds.
enum RcloneSecretField {
    Absent,
    Revealed(String),
    /// Obscured, and revealing to nothing: `rclone obscure ""`.
    Empty,
    /// Present, but not a value rclone could reveal; the reason, which never
    /// quotes the value.
    Unreadable(String),
}

/// Reads an rclone `IsPassword` field of `remote` the way rclone does
/// ([`reveal_rclone_password`]).
fn rclone_password_field(remote: &RcloneRemote, key: &str) -> RcloneSecretField {
    let Some(value) = remote.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) else {
        return RcloneSecretField::Absent;
    };
    match reveal_rclone_password(value) {
        Ok(revealed) if revealed.is_empty() => RcloneSecretField::Empty,
        Ok(revealed) => RcloneSecretField::Revealed(revealed),
        Err(e) => RcloneSecretField::Unreadable(e),
    }
}

/// What the header of an rclone.conf written by AeroFTP's own export says
/// about it. Every AeroFTP export since the first one (v3.4.7) opens with
/// `# Generated by AeroFTP` and `# Exported: <RFC 3339>`. Files that name the
/// AeroFTP version put it on the first line (`# Generated by AeroFTP 4.2.0 - ...`).
/// rclone keeps both lines when it rewrites the file. A build from before the
/// version bump still writes the version it was compiled with, so the line is
/// read from whatever version it names, not from a release number in this comment.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct AeroftpExport {
    /// `None` when the stamp is missing or does not parse.
    exported: Option<chrono::DateTime<chrono::Utc>>,
    /// `None` when the header does not name an AeroFTP version.
    version: Option<(u32, u32, u32)>,
}

/// `major.minor.patch` of an AeroFTP version, ignoring a pre-release suffix.
fn parse_aeroftp_version(text: &str) -> Option<(u32, u32, u32)> {
    let mut parts = text.split(['-', '+']).next()?.split('.');
    let mut next = || parts.next()?.parse::<u32>().ok();
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

/// The AeroFTP export header of `content`, `None` for any other rclone.conf.
fn aeroftp_export_header(content: &str) -> Option<AeroftpExport> {
    let mut export: Option<AeroftpExport> = None;
    for line in content.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        if !line.starts_with('#') {
            break;
        }
        if let Some(rest) = line.strip_prefix("# Generated by AeroFTP") {
            let version = rest
                .split_whitespace()
                .next()
                .and_then(parse_aeroftp_version);
            export = Some(AeroftpExport {
                exported: None,
                version,
            });
        } else if let Some(stamp) = line.strip_prefix("# Exported:") {
            if let Some(export) = export.as_mut() {
                export.exported = chrono::DateTime::parse_from_rfc3339(stamp.trim())
                    .ok()
                    .map(|t| t.with_timezone(&chrono::Utc));
            }
        }
    }
    export
}

/// Until when AeroFTP's own export wrote a field obscured that rclone keeps
/// plain, as the release of the version that fixed it: S3 `secret_access_key`
/// and the Azure `key` until v3.7.6 (bfa25d257), the Swift `key` until v4.0.5
/// (9abfe2634). A file stamped before that release came from a version that
/// obscured the field.
const AEROFTP_OBSCURED_S3_AZURE_UNTIL: (&str, &str) = ("2026-05-08T19:10:06Z", "3.7.6");
const AEROFTP_OBSCURED_SWIFT_UNTIL: (&str, &str) = ("2026-06-16T18:48:54Z", "4.0.5");

/// Shortest revealed plaintext accepted as a key AeroFTP used to obscure.
/// A clear key of 23 to 31 characters decodes to 1 to 7 bytes, and those
/// bytes are printable ASCII often enough (about 37% at one byte) to be
/// stored as the secret. Eight characters is the shortest real secret this
/// path is meant to recover (a Swift password); S3, Azure and B2 keys are longer.
const MIN_REVEALED_PLAIN_SECRET_LEN: usize = 8;

/// What an rclone import says of a remote whose saved Proton session it
/// stored: said by the writer after the store, never by the parser, since the
/// store may keep the session out.
pub const RCLONE_SESSION_SHARED: &str = "rclone's saved session was imported and is now shared with rclone: the first of the two to refresh it keeps it, the other signs in again";

/// [`RCLONE_SESSION_SHARED`] for a configuration template.
pub const TEMPLATE_SESSION_SHARED: &str = "the saved session in the template was imported and is now shared with the external configuration: the first of the two to refresh it keeps it, the other signs in again";

/// What an rclone import says of a Dosya WebDAV remote that names no workspace.
const DOSYA_WORKSPACE_MISSING: &str = "Dosya needs your workspace in the address: edit the imported profile to https://api.dosya.dev/webdav/<workspace id or name>/All/";

/// Appends the notes about credentials left out to the warning the profile
/// already carries.
fn with_credential_notes(mut mapped: MappedProfile, notes: Vec<String>) -> MappedProfile {
    if !notes.is_empty() {
        let notes = notes.join("; ");
        mapped.credential_warning = Some(match mapped.credential_warning.take() {
            Some(previous) => format!("{previous}; {notes}"),
            None => notes,
        });
    }
    mapped
}

/// Obscure a plaintext password using rclone's AES-256-CTR scheme.
/// Output: base64url(random_IV_16 || AES-256-CTR(plaintext))
pub(crate) fn obscure_password(plaintext: &str) -> Result<String, String> {
    use aes::cipher::{KeyIvInit, StreamCipher};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let iv = crate::crypto::random_bytes(16);
    let mut buf = plaintext.as_bytes().to_vec();

    type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;
    let mut cipher = Aes256Ctr::new((&RCLONE_CRYPT_KEY).into(), iv.as_slice().into());
    cipher.apply_keystream(&mut buf);

    let mut output = Vec::with_capacity(16 + buf.len());
    output.extend_from_slice(&iv);
    output.extend_from_slice(&buf);

    Ok(URL_SAFE_NO_PAD.encode(&output))
}

// ============ INI Parser ============

/// A parsed rclone remote: section name → key/value pairs.
pub(crate) type RcloneRemote = HashMap<String, String>;

/// Maximum number of remotes to parse.
///
/// A 10 MB config (the caller's cap) holds hundreds of thousands of minimal
/// `[name]\ntype=ftp\npass=x` sections, and each imported credential costs a
/// full read-modify-rewrite of the vault, so an uncapped parse turns one file
/// into a quadratic write storm. Matches the cap the other importers use.
const MAX_REMOTES: usize = 10_000;

/// At most this many syntax diagnostics are kept per parse; the rest are counted
/// into one closing summary, so a template under the input cap cannot make the
/// parser retain one diagnostic per line.
const MAX_PARSE_ISSUES: usize = 200;

/// A block name quoted in a diagnostic is cut to this many characters, so a
/// huge header is never copied into every diagnostic of its block.
const MAX_ISSUE_BLOCK_NAME_CHARS: usize = 120;

/// Bounded storage for parse diagnostics: block names are cloned (and cut) only
/// for a diagnostic that is kept, and everything past [`MAX_PARSE_ISSUES`] is
/// only counted.
struct ParseIssueSink {
    kept: Vec<IniParseIssue>,
    dropped: usize,
    first_dropped_line: usize,
}

impl ParseIssueSink {
    fn new() -> Self {
        Self {
            kept: Vec::new(),
            dropped: 0,
            first_dropped_line: 0,
        }
    }

    fn push(&mut self, line: usize, block_name: Option<&str>, message: impl FnOnce() -> String) {
        if self.kept.len() >= MAX_PARSE_ISSUES {
            if self.dropped == 0 {
                self.first_dropped_line = line;
            }
            self.dropped += 1;
            return;
        }
        self.kept.push(IniParseIssue {
            line,
            block_name: block_name.map(issue_block_name),
            message: message(),
        });
    }

    fn finish(mut self) -> Vec<IniParseIssue> {
        if self.dropped > 0 {
            self.kept.push(IniParseIssue {
                line: self.first_dropped_line,
                block_name: None,
                message: format!(
                    "{} more syntax issues from line {} on are not listed.",
                    self.dropped, self.first_dropped_line
                ),
            });
        }
        self.kept
    }
}

/// The block name as a diagnostic quotes it: whole when short, otherwise its
/// first [`MAX_ISSUE_BLOCK_NAME_CHARS`] characters followed by `...`.
fn issue_block_name(name: &str) -> String {
    let name = crate::bridge_shared::sanitize_warning_name(name, "rclone remote");
    match name.char_indices().nth(MAX_ISSUE_BLOCK_NAME_CHARS) {
        Some((cut, _)) => format!("{}...", &name[..cut]),
        None => name,
    }
}

/// A syntax diagnostic produced while parsing an INI configuration template.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IniParseIssue {
    pub line: usize,
    pub block_name: Option<String>,
    pub message: String,
}

/// An INI `[name]` block together with the 1-based line number of its first header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IniSectionWithSpan {
    pub name: String,
    pub start_line: usize,
    pub data: RcloneRemote,
}

/// Result of span- and line-aware INI parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IniSpanParseResult {
    pub sections: Vec<IniSectionWithSpan>,
    pub issues: Vec<IniParseIssue>,
    pub capped: bool,
}

/// Parse INI `[name]` / `key = value` blocks while preserving first-seen block
/// order, 1-based start lines, and per-line structural diagnostics.
///
/// Key merging, trimming, comment handling, and the `MAX_REMOTES` cap match
/// [`parse_rclone_conf`] identically.
pub(crate) fn parse_ini_sections_with_spans(content: &str) -> IniSpanParseResult {
    let mut sections: Vec<IniSectionWithSpan> = Vec::new();
    let mut index_by_name: HashMap<String, usize> = HashMap::new();
    let mut issues = ParseIssueSink::new();
    let mut current_section: Option<usize> = None;
    let mut capped = false;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_num = idx + 1;
        let stripped = if idx == 0 {
            raw_line.strip_prefix('\u{FEFF}').unwrap_or(raw_line)
        } else {
            raw_line
        };
        let line = stripped.trim();

        // Skip empty lines and comments
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }

        // Section header: [name]
        if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let name = inner.trim().to_string();
            if name.is_empty() {
                issues.push(
                    line_num,
                    current_section.map(|i| sections[i].name.as_str()),
                    || format!("Empty block header '[]' on line {} was ignored.", line_num),
                );
                continue;
            }
            if let Some(&existing_idx) = index_by_name.get(&name) {
                issues.push(line_num, Some(&name), || {
                    format!(
                        "Duplicate block header '[{}]' on line {}; keys merge into the earlier block.",
                        issue_block_name(&name),
                        line_num
                    )
                });
                current_section = Some(existing_idx);
            } else if sections.len() >= MAX_REMOTES {
                capped = true;
                issues.push(line_num, Some(&name), || {
                    format!(
                        "Stopped parsing at the {MAX_REMOTES}-profile limit on line {}.",
                        line_num
                    )
                });
                break;
            } else {
                let new_idx = sections.len();
                index_by_name.insert(name.clone(), new_idx);
                sections.push(IniSectionWithSpan {
                    name,
                    start_line: line_num,
                    data: HashMap::new(),
                });
                current_section = Some(new_idx);
            }
            continue;
        }

        if line.starts_with('[') {
            issues.push(
                line_num,
                current_section.map(|i| sections[i].name.as_str()),
                || {
                    format!(
                        "Malformed block header on line {}: expected closing ']'.",
                        line_num
                    )
                },
            );
            continue;
        }

        // Key = value
        if let Some((raw_key, raw_value)) = line.split_once('=') {
            let key = raw_key.trim().to_lowercase();
            let value = raw_value.trim().to_string();
            if let Some(sec_idx) = current_section {
                if key.is_empty() {
                    issues.push(line_num, Some(&sections[sec_idx].name), || {
                        format!("Missing key name before '=' on line {}.", line_num)
                    });
                }
                sections[sec_idx].data.insert(key, value);
            } else {
                issues.push(line_num, None, || {
                    format!(
                        "Key-value entry on line {} appears outside any [name] block and was ignored.",
                        line_num
                    )
                });
            }
        } else {
            issues.push(
                line_num,
                current_section.map(|i| sections[i].name.as_str()),
                || {
                    format!(
                        "Unrecognized syntax on line {}: expected [name] or key = value.",
                        line_num
                    )
                },
            );
        }
    }

    IniSpanParseResult {
        sections,
        issues: issues.finish(),
        capped,
    }
}

/// Parse rclone.conf INI format into named sections.
#[cfg(test)]
fn parse_rclone_conf(content: &str) -> HashMap<String, RcloneRemote> {
    let parsed = parse_ini_sections_with_spans(content);
    if parsed.capped {
        log::warn!("rclone import: stopped at the {MAX_REMOTES}-remote cap");
    }
    parsed
        .sections
        .into_iter()
        .map(|section| (section.name, section.data))
        .collect()
}

// ============ Type Mapping ============

#[derive(Default)]
struct MappedProfile {
    /// Why a credential the remote carried was left out, e.g. an `IsPassword`
    /// value that does not reveal. The profile still imports, without it, and
    /// the reason reaches `RcloneImportResult::warnings`.
    credential_warning: Option<String>,
    protocol: String,
    provider_id: Option<String>,
    host: String,
    port: u32,
    username: String,
    password: Option<String>,
    options: Option<serde_json::Value>,
    initial_path: Option<String>,
    /// AeroFTP-format `StoredTokens` JSON converted from the rclone
    /// `token = {...}` blob. The vault writer pairs this with the new
    /// per-profile id once the import is materialised. Issue #214.
    oauth_token: Option<String>,
    /// Jottacloud refresh-token JSON in the shape `JottacloudProvider`
    /// persists (`refresh_token`/`token_endpoint`/`username`), bound to the
    /// new per-profile vault key on import. Issue #214.
    jotta_refresh: Option<String>,
    /// rclone `protondrive` cached session converted to the JSON the native
    /// Proton Drive client keeps under `proton_native_session_<id>`.
    proton_session: Option<String>,
}

/// The `proton_mode` an imported Proton Drive profile gets: the native client
/// when this build has it, else the official CLI (which keeps its own session,
/// so an imported rclone session is then left out).
fn imported_proton_mode() -> &'static str {
    if cfg!(feature = "proton-native") {
        "native"
    } else {
        "cli"
    }
}

/// Key of the native Proton Drive session in the options the rclone export
/// path hands to [`export_rclone`] (never in a saved profile).
pub const PROTON_SESSION_OPTION: &str = "proton_native_session";

/// rclone's `protondrive` cached session as the JSON the native Proton Drive
/// client stores (`StoredSession`: `uid`, `access_token`, `refresh_token`,
/// `key_password`). rclone keeps `client_uid`, `client_access_token`,
/// `client_refresh_token` and `client_salted_key_pass`, the last being the
/// key password that unlocks the account keys (the same secret the browser
/// sign-in hands over), base64-encoded by Proton-API-Bridge
/// (`common/user.go`). `None` unless all four are present and the key
/// password decodes.
fn rclone_proton_session_to_aeroftp(remote: &RcloneRemote) -> Option<String> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    let field = |key: &str| remote.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
    let uid = field("client_uid")?;
    let access_token = field("client_access_token")?;
    let refresh_token = field("client_refresh_token")?;
    let key_password = STANDARD
        .decode(field("client_salted_key_pass")?)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|password| !password.is_empty())?;
    Some(
        serde_json::json!({
            "uid": uid,
            "access_token": access_token,
            "refresh_token": refresh_token,
            "key_password": key_password,
        })
        .to_string(),
    )
}

/// The reverse of [`rclone_proton_session_to_aeroftp`]: the `client_*` lines
/// rclone's `protondrive` backend reads its cached session from. `None` when
/// the session lacks a field rclone needs (it requires all four).
fn aeroftp_proton_session_to_rclone(session_json: &str) -> Option<[(&'static str, String); 4]> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    let value: serde_json::Value = serde_json::from_str(session_json).ok()?;
    let field = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    Some([
        ("client_uid", field("uid")?),
        ("client_access_token", field("access_token")?),
        ("client_refresh_token", field("refresh_token")?),
        (
            "client_salted_key_pass",
            STANDARD.encode(field("key_password")?.as_bytes()),
        ),
    ])
}

/// Convert an rclone `token = {...}` blob to the JSON shape AeroFTP's vault
/// stores under `oauth_<provider>` keys (`StoredTokens`). rclone uses
/// RFC 3339 `"expiry"` while AeroFTP uses a Unix `expires_at`; the
/// conversion is otherwise field-for-field. Returns `None` when the blob
/// lacks `access_token` or is not valid JSON. Issue #214.
fn rclone_token_to_aeroftp(blob: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(blob).ok()?;
    let access_token = value.get("access_token")?.as_str()?.to_string();
    if access_token.is_empty() {
        return None;
    }
    let refresh_token = value
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let token_type = value
        .get("token_type")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Bearer")
        .to_string();
    let expires_at = value
        .get("expiry")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp());
    let aeroftp = serde_json::json!({
        "access_token": access_token,
        "refresh_token": refresh_token,
        "expires_at": expires_at,
        "token_type": token_type,
        "scopes": serde_json::Value::Array(Vec::new()),
    });
    serde_json::to_string_pretty(&aeroftp).ok()
}

/// Inverse of [`rclone_token_to_aeroftp`]: convert AeroFTP's stored
/// `StoredTokens` JSON (Unix `expires_at`) into the rclone `token = {...}`
/// blob (RFC 3339 `expiry`) the OAuth backends expect. Returns `None` when the
/// stored value lacks a usable `access_token`. `token_type` defaults to
/// `Bearer`; `refresh_token` and `expiry` are emitted only when present (rclone
/// treats a missing expiry as "refresh on first use", the safe default for an
/// exported token). Issue #128-D.
fn aeroftp_token_to_rclone(blob: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(blob).ok()?;
    let access_token = value.get("access_token")?.as_str()?.to_string();
    if access_token.is_empty() {
        return None;
    }
    let token_type = value
        .get("token_type")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Bearer")
        .to_string();
    let mut out = serde_json::Map::new();
    out.insert(
        "access_token".into(),
        serde_json::Value::String(access_token),
    );
    out.insert("token_type".into(), serde_json::Value::String(token_type));
    if let Some(refresh) = value
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        out.insert(
            "refresh_token".into(),
            serde_json::Value::String(refresh.to_string()),
        );
    }
    if let Some(expiry) = value
        .get("expires_at")
        .and_then(|v| v.as_i64())
        .and_then(|ts| chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0))
    {
        out.insert(
            "expiry".into(),
            serde_json::Value::String(expiry.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        );
    }
    serde_json::to_string(&serde_json::Value::Object(out)).ok()
}

/// rclone's zoho backend sends `Authorization: <token_type> <access_token>`.
/// Zoho's API accepts `Zoho-oauthtoken`, not `Bearer`. AeroFTP stores the
/// latter (our connect path rewrites the header). Force the rclone type so
/// an exported remote does not get F6016 "URL Rule is not configured".
fn zoho_rclone_token_type(token_json: &str) -> String {
    let mut value: serde_json::Value = match serde_json::from_str(token_json) {
        Ok(v) => v,
        Err(_) => return token_json.to_string(),
    };
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "token_type".into(),
            serde_json::Value::String("Zoho-oauthtoken".into()),
        );
    }
    serde_json::to_string(&value).unwrap_or_else(|_| token_json.to_string())
}

/// Append the rclone OAuth credential block for an OAuth-token backend.
///
/// AeroFTP mints its OAuth tokens with the user's own (BYO) OAuth app, so
/// rclone can refresh them only when the config carries the SAME
/// `client_id`/`client_secret`; rclone's built-in app cannot. The export path
/// injects all three from the vault into the profile `options` under private
/// `__aeroftp_oauth_*` keys. When every piece is present we emit a usable,
/// refreshable remote; otherwise we emit a guidance comment instead of a
/// silently broken half-remote. Issue #128-D.
///
/// The guidance goes to `notes`, which the exporter writes above the
/// `[remote]` header: rclone keeps a comment with the section that follows
/// it, so a comment left inside the body moves under the NEXT remote the
/// first time rclone rewrites the file (a reconnect does exactly that).
fn push_oauth_credentials(
    output: &mut String,
    notes: &mut String,
    remote_name: &str,
    options: Option<&serde_json::Value>,
) {
    push_oauth_credentials_inner(output, notes, remote_name, options, None);
}

fn push_oauth_credentials_inner(
    output: &mut String,
    notes: &mut String,
    remote_name: &str,
    options: Option<&serde_json::Value>,
    force_token_type: Option<&str>,
) {
    let get = |k: &str| {
        options
            .and_then(|o| o.get(k))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let token = get("__aeroftp_oauth_token")
        .and_then(aeroftp_token_to_rclone)
        .map(|tok| match force_token_type {
            Some("Zoho-oauthtoken") => zoho_rclone_token_type(&tok),
            _ => tok,
        });
    let client_id = get("__aeroftp_oauth_client_id");
    let client_secret = get("__aeroftp_oauth_client_secret");
    match (token, client_id, client_secret) {
        (Some(tok), Some(cid), Some(csec)) => {
            output.push_str(&format!("client_id = {}\n", cid));
            output.push_str(&format!("client_secret = {}\n", csec));
            output.push_str(&format!("token = {}\n", tok));
        }
        _ => {
            notes.push_str(&format!(
                "# OAuth credentials not exported (client_id/client_secret/token\n\
                 # unavailable in the vault). Run `rclone config reconnect {}`\n\
                 # to authorize this remote before use.\n",
                rclone_shell_arg(remote_name, true)
            ));
        }
    }
}

/// Build the Jotta refresh-token blob in the shape `JottacloudProvider`
/// persists locally (issue #214). rclone stores `username`, `token = {...}`
/// (with the same fields as OAuth2 providers) and a `client_id`. We extract
/// the refresh token and rebuild the persistence shape so reconnecting on
/// the destination device skips the single-use login token.
fn rclone_jotta_to_aeroftp(remote: &RcloneRemote) -> Option<String> {
    let token_blob = remote.get("token")?;
    let token: serde_json::Value = serde_json::from_str(token_blob).ok()?;
    let refresh_token = token
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;
    let username = remote.get("user").map(|s| s.as_str()).unwrap_or("");
    // rclone's jottacloud backend uses the JAR token endpoint by default;
    // surface it the same way `JottacloudProvider` does after a successful
    // reconnect, but leave it empty when rclone did not store it so the
    // provider re-discovers OIDC on first use.
    let token_endpoint = remote
        .get("token_endpoint")
        .map(|s| s.as_str())
        .unwrap_or("");
    let blob = serde_json::json!({
        "refresh_token": refresh_token,
        "token_endpoint": token_endpoint,
        "username": username,
    });
    serde_json::to_string(&blob).ok()
}

// Provider tables now live in `crate::bridge_shared` (Refactor 6): a single
// source for every importer instead of per-module duplicates.

/// An rclone backend the bridge carries, by rclone's own `type` name.
#[cfg(test)]
pub(crate) struct RcloneBridgeBackend {
    pub rclone_type: &'static str,
    /// How the docs name it; `None` keeps a backend out of the published
    /// figures (Google Photos: the provider is on hold, import only).
    pub label: Option<&'static str>,
    /// Whether `export_rclone` writes it (every listed type imports).
    pub exported: bool,
}

/// Every rclone backend type the bridge maps, the one list the published
/// figures come from (README, CLI guide). `crypt` and `alias` are not storage
/// backends and stay out: they wrap one of these. Tests pin this list to the
/// `type = ...` lines `export_rclone` writes, to the arms `map_remote` reads,
/// and to the docs, so none of them can drift alone again (the README said
/// 17 while the code carried 24).
#[cfg(test)]
pub(crate) const RCLONE_BRIDGE_BACKENDS: &[RcloneBridgeBackend] = &[
    backend("ftp", "FTP"),
    backend("sftp", "SFTP"),
    backend("s3", "S3"),
    backend("webdav", "WebDAV"),
    backend("drive", "Google Drive"),
    backend("dropbox", "Dropbox"),
    backend("onedrive", "OneDrive"),
    backend("mega", "MEGA"),
    backend("internxt", "Internxt"),
    backend("filen", "Filen"),
    backend("box", "Box"),
    backend("pcloud", "pCloud"),
    backend("azureblob", "Azure Blob"),
    backend("swift", "Swift"),
    backend("yandex", "Yandex Disk"),
    backend("zoho", "Zoho WorkDrive"),
    backend("koofr", "Koofr"),
    backend("jottacloud", "Jottacloud"),
    backend("b2", "Backblaze B2"),
    backend("opendrive", "OpenDrive"),
    backend("drime", "Drime"),
    backend("kdrive", "kDrive"),
    backend("cloudinary", "Cloudinary"),
    backend("imagekit", "ImageKit"),
    backend("protondrive", "Proton Drive"),
    backend("dosya", "Dosya"),
    RcloneBridgeBackend {
        rclone_type: "gphotos",
        label: None,
        exported: false,
    },
];

#[cfg(test)]
const fn backend(rclone_type: &'static str, label: &'static str) -> RcloneBridgeBackend {
    RcloneBridgeBackend {
        rclone_type,
        label: Some(label),
        exported: true,
    }
}

/// The backends the docs count: listed, exported and imported.
#[cfg(test)]
fn rclone_published_backends() -> impl Iterator<Item = &'static RcloneBridgeBackend> {
    RCLONE_BRIDGE_BACKENDS
        .iter()
        .filter(|b| b.label.is_some() && b.exported)
}

/// A boolean option as rclone reads it, through Go's `strconv.ParseBool`:
/// `1 t T TRUE true True` and `0 f F FALSE false False`, nothing else. Reading
/// only `true` and `1` left `no_check_certificate = TRUE` verifying and
/// `tls = True` in cleartext.
fn rclone_bool(value: &str) -> Option<bool> {
    match value.trim() {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// The longest `key_file` an expansion may produce: Linux's `PATH_MAX`. A
/// longer path names no file on any platform AeroFTP runs on.
const MAX_RCLONE_KEY_PATH_BYTES: usize = 4096;

/// A `key_file` path as rclone opens it: environment variables expanded
/// (`${HOME}`, `$HOME`, unset ones empty, as Go's `os.ExpandEnv`), with
/// `RCLONE_CONFIG_DIR` the folder of the file being read, which rclone sets
/// for its own config. A leading `~` is left to the key loader, which expands
/// it. Kept literal, `${HOME}/.ssh/id_ed25519` named no file and the profile
/// stopped signing in.
/// `None` when the result would pass [`MAX_RCLONE_KEY_PATH_BYTES`]: the
/// length is checked before each piece is added, so `${PATH}` repeated a
/// million times stops at the cap instead of allocating hundreds of MB.
fn expand_rclone_path(path: &str, config_dir: Option<&Path>) -> Option<String> {
    let lookup = |name: &str| -> String {
        if name == "RCLONE_CONFIG_DIR" {
            if let Some(dir) = config_dir {
                return dir.to_string_lossy().into_owned();
            }
        }
        std::env::var(name).unwrap_or_default()
    };
    let is_name = |c: char| c == '_' || c.is_ascii_alphanumeric();
    let mut out = String::with_capacity(path.len().min(MAX_RCLONE_KEY_PATH_BYTES));
    let push = |out: &mut String, piece: &str| -> Option<()> {
        (out.len() + piece.len() <= MAX_RCLONE_KEY_PATH_BYTES).then(|| out.push_str(piece))
    };
    let mut rest = path;
    while let Some(at) = rest.find('$') {
        push(&mut out, &rest[..at])?;
        let after = &rest[at + 1..];
        if let Some(braced) = after.strip_prefix('{') {
            match braced.find('}') {
                Some(end) => {
                    push(&mut out, &lookup(&braced[..end]))?;
                    rest = &braced[end + 1..];
                }
                None => {
                    push(&mut out, &rest[at..])?;
                    rest = "";
                }
            }
        } else {
            let end = after.find(|c: char| !is_name(c)).unwrap_or(after.len());
            if end == 0 {
                push(&mut out, "$")?;
            } else {
                push(&mut out, &lookup(&after[..end]))?;
            }
            rest = &after[end..];
        }
    }
    push(&mut out, rest)?;
    Some(out)
}

/// The folder `${RCLONE_CONFIG_DIR}` names for the file at `config_path`,
/// made absolute against the current folder. A bare `rclone.conf` (the CLI
/// passes the argument as typed) has an empty parent, and the key path
/// `${RCLONE_CONFIG_DIR}/id_ed25519` became `/id_ed25519`.
fn rclone_config_dir(config_path: &Path) -> Option<std::path::PathBuf> {
    std::path::absolute(config_path)
        .ok()?
        .parent()
        .map(Path::to_path_buf)
}

/// The characters that separate path components in a key path: `/` and, on
/// Windows only, `\\`. On Unix a backslash is part of a file name.
#[cfg(windows)]
const KEY_PATH_SEPARATORS: &[char] = &['/', '\\'];
#[cfg(not(windows))]
const KEY_PATH_SEPARATORS: &[char] = &['/'];

/// A key path written under the file's own folder (`${RCLONE_CONFIG_DIR}/...`
/// or `$RCLONE_CONFIG_DIR/...` with no other variable) joined onto that folder
/// with `Path::push`, one component at a time, so the platform separator is
/// used: a Windows folder in verbatim form (`\\?\C:\...`) does not accept `/`.
/// `None` for any other path, which keeps the textual expansion.
fn join_under_config_dir(key_file: &str, config_dir: Option<&Path>) -> Option<String> {
    let dir = config_dir?;
    let rest = key_file
        .strip_prefix("${RCLONE_CONFIG_DIR}")
        .or_else(|| key_file.strip_prefix("$RCLONE_CONFIG_DIR"))?;
    if !rest.starts_with(KEY_PATH_SEPARATORS) || rest.contains('$') {
        return None;
    }
    let mut joined = dir.to_path_buf();
    for component in rest.split(KEY_PATH_SEPARATORS).filter(|c| !c.is_empty()) {
        joined.push(component);
    }
    let joined = joined.to_string_lossy().into_owned();
    (joined.len() <= MAX_RCLONE_KEY_PATH_BYTES).then_some(joined)
}

/// Expand every `key_file` the way rclone does ([`expand_rclone_path`]) once,
/// where the folder of the file is known.
fn expand_rclone_key_files(
    sections: &mut HashMap<String, RcloneRemote>,
    config_dir: Option<&Path>,
) -> Result<(), String> {
    for (name, remote) in sections.iter_mut() {
        if let Some(key_file) = remote.get_mut("key_file") {
            if let Some(joined) = join_under_config_dir(key_file, config_dir) {
                *key_file = joined;
            } else if key_file.contains('$') {
                *key_file = expand_rclone_path(key_file, config_dir).ok_or_else(|| {
                    format!(
                        "the key_file of '{}' expands past {} bytes, which names no file; \
                         check its environment variables",
                        crate::bridge_shared::sanitize_warning_name(name, "rclone remote")
                            .replace(['\n', '\r'], " "),
                        MAX_RCLONE_KEY_PATH_BYTES
                    )
                })?;
            }
        }
    }
    Ok(())
}

/// Distinguishes an rclone.conf import from a configuration-template import so
/// backend warnings and skip reasons are written with native terminology at creation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ImportSourceKind {
    RcloneFile,
    Template,
}

const RCLONE_CONSUMED_KEYS: &[(&str, &[&str])] = &[
    (
        "ftp",
        &["host", "pass", "port", "user", "tls", "explicit_tls"],
    ),
    (
        "sftp",
        &["host", "key_file", "key_file_pass", "pass", "port", "user"],
    ),
    (
        "s3",
        &[
            "access_key_id",
            "bucket",
            "endpoint",
            "force_path_style",
            "provider",
            "region",
            "secret_access_key",
            "use_path_style",
        ],
    ),
    ("webdav", &["pass", "url", "user", "vendor"]),
    ("drive", &["root_folder_id", "token"]),
    ("dropbox", &["drive_type", "token"]),
    ("onedrive", &["token"]),
    ("mega", &["pass", "user"]),
    ("internxt", &["email", "pass"]),
    ("filen", &["api_key", "email", "password"]),
    ("box", &["token"]),
    ("pcloud", &["hostname", "token"]),
    ("azureblob", &["account", "container", "key"]),
    (
        "swift",
        &[
            "auth",
            "container",
            "key",
            "region",
            "tenant",
            "tenant_id",
            "token",
            "user",
        ],
    ),
    ("zoho", &["region", "root_folder_id", "token"]),
    ("koofr", &["endpoint", "password", "user"]),
    ("jottacloud", &["token", "token_endpoint", "user"]),
    ("b2", &["account", "bucket", "key"]),
    ("opendrive", &["password", "username"]),
    ("drime", &["access_token", "root_folder_id", "workspace_id"]),
    ("kdrive", &["drive_id", "root_folder_id", "token"]),
    (
        "cloudinary",
        &["api_key", "api_secret", "cloud_name", "upload_prefix"],
    ),
    ("imagekit", &["endpoint", "private_key", "public_key"]),
    ("protondrive", &["username"]),
    ("dosya", &["api_key", "api_url", "workspace_id"]),
    ("filelu", &["port"]),
    ("alias", &["remote"]),
    (
        "crypt",
        &[
            "directory_name_encryption",
            "filename_encryption",
            "password",
            "password2",
            "remote",
        ],
    ),
];

fn rclone_field_is_consumed(rclone_type: &str, key: &str) -> bool {
    if [
        "type",
        "host",
        "endpoint",
        "hostname",
        "auth",
        "upload_prefix",
    ]
    .contains(&key)
    {
        return true;
    }
    RCLONE_CONSUMED_KEYS
        .iter()
        .find(|(backend, _)| *backend == rclone_type)
        .is_some_and(|(_, keys)| keys.contains(&key))
}

fn failed_consumed_fields<'a>(
    unresolved: &'a RcloneUnresolvedFields,
    name: &str,
    rclone_type: &str,
) -> Vec<&'a str> {
    let mut fields: Vec<&str> = unresolved
        .get(name)
        .into_iter()
        .flatten()
        .filter(|key| rclone_field_is_consumed(rclone_type, key))
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    fields
}

/// Infomaniak kDrive's API host and the `root_folder_id` of the whole user
/// root; rclone defaults a missing or empty one to the Private folder.
const KDRIVE_API_HOST: &str = "api.infomaniak.com";
const KDRIVE_ROOT_FOLDER_ID: &str = "1";

/// The one refusal for a kDrive `token` blob that is not the static Bearer
/// token AeroFTP stores: fixed text, so it never quotes the token.
const KDRIVE_TOKEN_INVALID: &str =
    "kdrive remote token must be a static Bearer token without a refresh_token \
     or a real expiry; use an API token from Infomaniak Manager \
     (Developer > API Tokens)";

/// A kDrive drive ID as written: nonempty ASCII decimal digits.
fn kdrive_is_ascii_decimal(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

/// A static Bearer token as AeroFTP holds and writes it: nonempty ASCII
/// graphic bytes only, so it survives an rclone config line unchanged.
fn kdrive_is_static_bearer_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// The fields rclone's kdrive backend decodes from its `token` JSON.
/// Serde refuses extra fields and duplicate JSON keys, which Go would
/// otherwise accept.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct KdriveTokenBlob {
    access_token: String,
    token_type: Option<String>,
    expiry: Option<String>,
}

/// The access token of an rclone kDrive `token` blob: `token_type` absent,
/// null, empty (Go's oauth2 reads an empty type as Bearer) or Bearer in any
/// case, and `expiry` absent, null or Go's zero time. Anything else is
/// refused with [`KDRIVE_TOKEN_INVALID`].
fn kdrive_static_token_from_rclone(blob: &str) -> Result<String, String> {
    let token: KdriveTokenBlob =
        serde_json::from_str(blob).map_err(|_| KDRIVE_TOKEN_INVALID.to_string())?;
    let bearer = token
        .token_type
        .as_deref()
        .is_none_or(|t| t.is_empty() || t.eq_ignore_ascii_case("bearer"));
    let no_expiry = token
        .expiry
        .as_deref()
        .is_none_or(|e| matches!(e, "0001-01-01T00:00:00Z" | "0001-01-01T00:00:00.000Z"));
    if bearer && no_expiry && kdrive_is_static_bearer_token(&token.access_token) {
        Ok(token.access_token)
    } else {
        Err(KDRIVE_TOKEN_INVALID.to_string())
    }
}

/// Whether rclone's kdrive backend, with its default encoding (`Display`,
/// `LeftSpace`, `RightSpace`, `InvalidUtf8`), names every folder of `path`
/// as kDrive does. A name with a space at one end, `.` or `..`, a control
/// character, or one of the characters rclone encodes those with is written
/// another way on the wire, so the same path would open another folder in
/// rclone than in AeroFTP, which looks names up as they are. So does a name
/// not in Unicode NFC (rclone normalizes it first, kdrive.go:277 and :403),
/// and one holding a backslash, a separator to AeroFTP's provider only.
fn kdrive_names_survive_rclone_encoding(path: &str) -> bool {
    path.split('/').filter(|name| !name.is_empty()).all(|name| {
        name != "."
            && name != ".."
            && !name.starts_with(' ')
            && !name.ends_with(' ')
            // rclone normalizes every name to NFC before it asks kDrive for
            // it; AeroFTP compares names as they are.
            && unicode_normalization::is_nfc(name)
            // AeroFTP's kDrive provider reads `\` as a separator, rclone's
            // as part of the name.
            && !name.contains('\\')
            && !name.chars().any(|c| {
                c.is_control()
                    || ('\u{2400}'..='\u{2421}').contains(&c)
                    || matches!(c, '\u{FF0E}' | '\u{FF0F}' | '\u{201B}' | '\u{FFFD}')
            })
    })
}

/// Refuse a kDrive folder path (a start folder, a crypt's folder) that the
/// rclone remote `base` would name differently from AeroFTP: one with a name
/// the default encoding rewrites, or any path under a remote that sets its
/// own `encoding`, whose rules AeroFTP does not apply.
fn kdrive_folder_rclone_names_alike(base: Option<&RcloneRemote>, path: &str) -> Result<(), String> {
    rclone_folder_names_alike(
        base,
        path,
        kdrive_names_survive_rclone_encoding,
        "kdrive remote sets its own encoding, so AeroFTP cannot tell which kDrive folder the path names",
        "kdrive folder has a name rclone's encoding writes another way (a space at one end, '.', '..', a backslash, a name not in Unicode NFC, or a control or encoding character), so AeroFTP cannot tell which kDrive folder it names",
    )
}

/// Shared folder-path check for rclone remotes whose names AeroFTP compares
/// literally: the workspace/drive root carries nothing, a remote's own
/// `encoding` override is refused, and otherwise `names_ok` decides whether
/// every folder name survives the default encoding.
fn rclone_folder_names_alike(
    base: Option<&RcloneRemote>,
    path: &str,
    names_ok: fn(&str) -> bool,
    custom_encoding_reason: &str,
    renamed_folder_reason: &str,
) -> Result<(), String> {
    if path.trim_matches('/').is_empty() {
        return Ok(());
    }
    if base
        .and_then(|remote| remote.get("encoding"))
        .is_some_and(|encoding| !encoding.trim().is_empty())
    {
        return Err(custom_encoding_reason.to_string());
    }
    if !names_ok(path) {
        return Err(renamed_folder_reason.to_string());
    }
    Ok(())
}

/// Whether rclone's dosya backend, with its default encoding (`Display`
/// (which is `Standard`: NUL, Slash, Ctl, Del, Dot), `BackSlash`,
/// `SingleQuote`, `DoubleQuote`, `LtGt`, `Ctl`, `LeftSpace`, `RightSpace`,
/// `InvalidUtf8`), names every folder of `path` as Dosya does. A space at
/// either end, `.`, `..`, a backslash, a quote, `<` or `>` is written with
/// another character on the wire, and control pictures, `QuoteRune` and the
/// fullwidth counterparts get quoted or decoded. Dosya's backend does not
/// normalize NFC, so non-NFC names that hold none of these pass.
fn dosya_names_survive_rclone_encoding(path: &str) -> bool {
    path.split('/').filter(|name| !name.is_empty()).all(|name| {
        name != "."
            && name != ".."
            && !name.starts_with(' ')
            && !name.ends_with(' ')
            && !name.chars().any(|c| {
                c.is_control()
                    || ('\u{2400}'..='\u{2421}').contains(&c)
                    || matches!(
                        c,
                        '\u{201B}'
                            | '\u{FF02}'
                            | '\u{FF07}'
                            | '\u{FF0E}'
                            | '\u{FF0F}'
                            | '\u{FF1C}'
                            | '\u{FF1E}'
                            | '\u{FF3C}'
                            | '\u{FFFD}'
                            | '\\'
                            | '\''
                            | '"'
                            | '<'
                            | '>'
                    )
            })
    })
}

fn dosya_folder_rclone_names_alike(base: Option<&RcloneRemote>, path: &str) -> Result<(), String> {
    rclone_folder_names_alike(
        base,
        path,
        dosya_names_survive_rclone_encoding,
        "dosya remote sets its own encoding, so AeroFTP cannot tell which Dosya folder the path names",
        "dosya folder has a name rclone's encoding writes another way (a space at one end, '.', '..', a backslash, or a quote, angle bracket, control or encoding character), so AeroFTP cannot tell which Dosya folder it names",
    )
}

/// Whether an rclone kDrive `endpoint` is the default
/// `https://api.infomaniak.com` (absent, empty or one trailing slash).
fn kdrive_endpoint_is_default(value: Option<&str>) -> bool {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => true,
        Some(endpoint) => endpoint
            .strip_suffix('/')
            .unwrap_or(endpoint)
            .eq_ignore_ascii_case("https://api.infomaniak.com"),
    }
}

/// Convert a single rclone or template section to an AeroFTP profile.
/// `aeroftp_export` is what the header says when AeroFTP's own export wrote the
/// file ([`aeroftp_export_header`]), `None` for any other rclone.conf.
fn map_remote(
    name: &str,
    remote: &RcloneRemote,
    aeroftp_export: Option<AeroftpExport>,
    source: ImportSourceKind,
) -> Result<MappedProfile, String> {
    let rclone_type = remote
        .get("type")
        .ok_or_else(|| "missing type field".to_string())?
        .to_lowercase();
    let account_name = crate::bridge_shared::sanitize_warning_name(name, "rclone remote");

    // An rclone `IsPassword` field. A value that does not reveal, or reveals
    // to nothing, is left out, and why goes to the import report through
    // `credential_notes`.
    let credential_notes = std::cell::RefCell::new(Vec::new());
    let note = |text: String| credential_notes.borrow_mut().push(text);
    let get_password = |key: &str| -> Option<String> {
        match rclone_password_field(remote, key) {
            RcloneSecretField::Absent => None,
            RcloneSecretField::Revealed(secret) => Some(secret),
            RcloneSecretField::Empty => {
                note(format!(
                    "{key} reveals to an empty value; imported without it"
                ));
                None
            }
            RcloneSecretField::Unreadable(why) => {
                let msg = match source {
                    ImportSourceKind::RcloneFile => format!(
                        "{key} does not reveal as an rclone-obscured password ({why}); imported without it"
                    ),
                    ImportSourceKind::Template => format!(
                        "{key} is not a valid obfuscated value ({why}); imported without it"
                    ),
                };
                note(msg);
                None
            }
        }
    };

    let get_str = |key: &str| remote.get(key).map(|s| s.as_str());
    // A secret rclone writes as it is, in a field that is not `IsPassword`
    // (S3 `secret_access_key`, the Azure, Swift and B2 `key`, the Drime,
    // Cloudinary and ImageKit keys): taken verbatim. Through the reveal codec,
    // a key that happens to decode came back as the noise it decodes to, and
    // was stored with no warning.
    let get_plain_secret = |key: &str| get_str(key).filter(|v| !v.is_empty()).map(str::to_string);
    // The same, for a field AeroFTP's own export once wrote obscured. Whether
    // the file came from such a version is read from its header: the version
    // when it names one, otherwise the date. rclone keeps that header when it
    // rewrites the file, so a key fixed later by hand can sit in an old export
    // in plain text, and a plain key can decode too. A reveal is therefore
    // taken only when it gives a key's shape (printable ASCII, no spaces),
    // and always reported; an empty one means no key.
    let get_aeroftp_plain_secret = |key: &str, (until, fixed_in): (&str, &str)| {
        let value = get_plain_secret(key)?;
        let Some(export) = aeroftp_export else {
            return Some(value);
        };
        let fixed = parse_aeroftp_version(fixed_in).expect("a constant version");
        let until = chrono::DateTime::parse_from_rfc3339(until)
            .expect("a constant RFC 3339 time")
            .with_timezone(&chrono::Utc);
        let written_obscured = match (export.version, export.exported) {
            (Some(version), _) => version < fixed,
            (None, Some(exported)) => exported < until,
            // A header with neither says nothing: read the file as rclone does.
            (None, None) => return Some(value),
        };
        let Ok(revealed) = reveal_rclone_password(&value) else {
            return Some(value);
        };
        let key_shaped = revealed.len() >= MIN_REVEALED_PLAIN_SECRET_LEN
            && revealed.bytes().all(|b| (0x21..=0x7e).contains(&b));
        if !written_obscured {
            if key_shaped && export.version.is_none() {
                let form_noun = match source {
                    ImportSourceKind::RcloneFile => "an rclone-obscured value",
                    ImportSourceKind::Template => "an obfuscated value",
                };
                note(format!(
                    "{key} also reads as {form_noun}, the form AeroFTP \
                     exports before {fixed_in} wrote; kept as written: if the profile \
                     does not sign in, export it again from a current AeroFTP"
                ));
            }
            return Some(value);
        }
        if revealed.is_empty() {
            // A 22-character value in the rclone alphabet decodes to an IV and
            // nothing else, so it reveals to empty whether it is obscure("")
            // or a clear key of that length. Both are left out, and the note
            // names both causes: calling every such value an obscured empty
            // key is wrong when the user typed a real 22-character key.
            note(format!(
                "{key} is 22 characters and reveals to an empty value. That is true of \
                 an obscured empty key and of a clear key of that length, so the two \
                 cannot be told apart; imported without it. If this was a real key, \
                 set it again"
            ));
            return None;
        }
        if !key_shaped {
            // A real old Swift password can contain a space or a non-ASCII
            // character, and a short clear key can reveal to one printable
            // byte. Neither is stored as the revealed text. The note says so;
            // the ciphertext stays as written, and the value itself stays out
            // of the note.
            note(format!(
                "{key} reveals to a value this import does not take (shorter than \
                 {MIN_REVEALED_PLAIN_SECRET_LEN} characters, or it contains a space or a \
                 non-ASCII character), so it was kept as written. AeroFTP exports before \
                 {fixed_in} wrote it obscured; if the profile does not sign in, set this \
                 key again"
            ));
            return Some(value);
        }
        note(format!(
            "{key} was revealed: AeroFTP exports before {fixed_in} wrote it obscured; \
             if the profile does not sign in, check this key"
        ));
        Some(revealed)
    };
    let get_port = |key: &str, default: u32| -> u32 {
        remote
            .get(key)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(default)
    };

    for key in ["host", "endpoint", "hostname", "auth", "upload_prefix"] {
        if get_str(key).is_some_and(host_field_carries_userinfo) {
            let safe_type = crate::bridge_shared::sanitize_warning_name(&rclone_type, "unknown");
            return Err(format!(
                "{safe_type} {key} must not contain userinfo (@); set credentials in their dedicated fields instead"
            ));
        }
    }

    let mapped = match rclone_type.as_str() {
        // ---- FTP ----
        "ftp" => {
            let host = get_str("host").unwrap_or("").to_string();
            if host.is_empty() {
                return Err("ftp remote has no host".to_string());
            }
            let flag = |k: &str| get_str(k).and_then(rclone_bool).unwrap_or(false);
            // rclone's `tls` is implicit FTPS, `explicit_tls` is AUTH TLS on 21.
            // Keep which one: an `ftps` profile without a mode is opened (and
            // exported back) as implicit, which an explicit server refuses.
            let tls_mode = if flag("tls") {
                Some("implicit")
            } else if flag("explicit_tls") {
                Some("explicit")
            } else {
                None
            };
            let protocol = if tls_mode.is_some() { "ftps" } else { "ftp" };
            let default_port = if tls_mode == Some("implicit") {
                990
            } else {
                21
            };

            Ok(MappedProfile {
                protocol: protocol.to_string(),
                provider_id: None,
                host,
                port: get_port("port", default_port),
                username: get_str("user").unwrap_or("anonymous").to_string(),
                password: get_password("pass"),
                options: tls_mode.map(|m| serde_json::json!({ "tlsMode": m })),
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- SFTP ----
        "sftp" => {
            let host = get_str("host").unwrap_or("").to_string();
            if host.is_empty() {
                return Err("sftp remote has no host".to_string());
            }
            Ok(MappedProfile {
                protocol: "sftp".to_string(),
                provider_id: None,
                host,
                port: get_port("port", 22),
                username: get_str("user").unwrap_or("root").to_string(),
                password: get_password("pass"),
                // The key the export writes as `key_file` (a path, never the
                // key bytes) and its obscured passphrase. Dropped here, a
                // key-auth profile came back password-only and stopped
                // signing in (measured on 2026-11-06: seven SFTP profiles).
                options: {
                    let mut options = serde_json::Map::new();
                    if let Some(key_file) =
                        get_str("key_file").map(str::trim).filter(|k| !k.is_empty())
                    {
                        options.insert(
                            "private_key_path".into(),
                            serde_json::Value::String(key_file.to_string()),
                        );
                    }
                    if let Some(pass) = get_password("key_file_pass") {
                        options.insert("key_passphrase".into(), serde_json::Value::String(pass));
                    }
                    (!options.is_empty()).then_some(serde_json::Value::Object(options))
                },
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- S3 ----
        "s3" => {
            let s3_provider = get_str("provider").unwrap_or("Other");
            let provider_id = crate::bridge_shared::map_s3_provider(s3_provider);
            let endpoint = get_str("endpoint").unwrap_or("").to_string();
            // rclone's `provider = Other` carries no vendor signal; refine via the
            // endpoint host so known presets (Filebase, IDrive e2, ...) land on
            // their provider id instead of the generic `custom-s3` bucket.
            let provider_id = if provider_id == "custom-s3" && !endpoint.is_empty() {
                crate::bridge_shared::map_s3_provider_from_endpoint(&endpoint)
            } else {
                provider_id
            };
            // A remote with no region is `us-east-1` everywhere but on the
            // presets whose own default it is not: Tigris (`auto`), Fastly
            // (the endpoint label, Frankfurt by default), and the presets
            // that arrive as `Other` with only an endpoint (Coritan, Dosya,
            // STRG, Telnyx, Edge Storage, Altare U3) or under their own
            // token (Scaleway, Akamai as `Linode`). For those the region is the endpoint's label
            // when the preset's template names one, else the preset's
            // default, never a blind `us-east-1` their region list does not
            // hold.
            let region = match get_str("region") {
                Some(region)
                    if (!matches!(provider_id, "tigris" | "fastly" | "coritan")
                        && !signs_with_preset_region(provider_id))
                        || !region.trim().is_empty() =>
                {
                    region.to_string()
                }
                _ if provider_id == "tigris" => "auto".to_string(),
                _ if provider_id == "fastly" => {
                    crate::profile_loader::s3_region_from_endpoint("fastly", &endpoint)
                        .unwrap_or_else(|| "eu-central-1".to_string())
                }
                _ if provider_id == "coritan" || signs_with_preset_region(provider_id) => {
                    let mut preset = HashMap::new();
                    crate::profile_loader::apply_s3_profile_defaults(
                        &mut preset,
                        Some(provider_id),
                        &endpoint,
                    );
                    preset
                        .remove("region")
                        .unwrap_or_else(|| "us-east-1".to_string())
                }
                _ => "us-east-1".to_string(),
            };

            // Keep the full URL in options, but give the profile separate
            // host and port fields, including for a bare host:port.
            let mut port = 443;
            let host = if !endpoint.is_empty() {
                let (host, inline) = endpoint_address(&endpoint)
                    .ok_or_else(|| "s3 host is not a valid endpoint".to_string())?;
                port = inline.map(u32::from).unwrap_or_else(|| {
                    if http_scheme_of(&endpoint).is_some_and(|(scheme, _)| scheme == "http://") {
                        80
                    } else {
                        443
                    }
                });
                host
            } else if provider_id == "amazon-s3" {
                format!("s3.{}.amazonaws.com", region)
            } else if provider_id == "fastly" {
                // rclone's Fastly provider is named by region; the host is the
                // region label under the Fastly domain.
                format!("{}.object.fastlystorage.app", region.trim())
            } else {
                // Generic S3: need endpoint
                return Err("s3 remote has no endpoint".to_string());
            };

            let mut options = serde_json::Map::new();
            if let Some(bucket) = get_str("bucket") {
                if !bucket.is_empty() {
                    options.insert(
                        "bucket".into(),
                        serde_json::Value::String(bucket.to_string()),
                    );
                }
            }
            options.insert("region".into(), serde_json::Value::String(region));
            if let Some(ep) = get_str("endpoint") {
                if !ep.is_empty() {
                    // A scheme in any case is stored lowercase: the S3 client
                    // strips only `https://` / `http://` for virtual-hosted URLs.
                    let ep = http_scheme_of(ep).map_or_else(
                        || ep.to_string(),
                        |(scheme, rest)| format!("{scheme}{rest}"),
                    );
                    options.insert("endpoint".into(), serde_json::Value::String(ep));
                }
            }
            // Path-style access (common for non-AWS)
            let path_style = get_str("force_path_style")
                .or(get_str("use_path_style"))
                .and_then(rclone_bool)
                .unwrap_or(provider_id != "amazon-s3");
            options.insert("pathStyle".into(), serde_json::Value::Bool(path_style));

            Ok(MappedProfile {
                protocol: "s3".to_string(),
                provider_id: Some(provider_id.to_string()),
                host,
                port,
                username: get_str("access_key_id").unwrap_or("").to_string(),
                password: get_aeroftp_plain_secret(
                    "secret_access_key",
                    AEROFTP_OBSCURED_S3_AZURE_UNTIL,
                ),
                options: Some(serde_json::Value::Object(options)),
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- WebDAV ----
        "webdav" => {
            let url = get_str("url").unwrap_or("").to_string();
            if url.is_empty() {
                return Err("webdav remote has no url".to_string());
            }
            // rclone refuses such a URL, and the split below would read the
            // server after the backslash instead of the one before it.
            if crate::bridge_shared::authority_has_backslash(url.trim()) {
                return Err("webdav remote url has a backslash in its host".to_string());
            }
            let vendor = get_str("vendor").unwrap_or("other");
            let provider_id = crate::bridge_shared::map_webdav_vendor(vendor);

            // Parse URL to extract host and base path
            let (host, base_path, port) = parse_webdav_url(&url);
            // A hosted Nextcloud preset exports as `vendor = nextcloud`: its
            // host names the preset back.
            let provider_id = match provider_id {
                "nextcloud" => {
                    crate::bridge_shared::nextcloud_preset_for_host(&host).unwrap_or(provider_id)
                }
                // `vendor = other` (or none) names no preset; a plain WebDAV
                // preset exports exactly so, and its url names the preset
                // back (a mailru-cloud profile came back as custom-webdav
                // before this).
                _ if vendor.trim().eq_ignore_ascii_case("other") => {
                    crate::bridge_shared::map_webdav_provider_from_url(&url).unwrap_or(provider_id)
                }
                other => other,
            };

            let mut options = serde_json::Map::new();
            if !base_path.is_empty() {
                options.insert("basePath".into(), serde_json::Value::String(base_path));
            }
            // The scheme the url names, which the connect reads as
            // `webdavScheme` (`tls_mode`): without it `http://nas:8080`
            // came back as HTTPS on 8080, at connect and in the next export.
            let scheme = url
                .trim()
                .split_once("://")
                .map(|(s, _)| s.to_ascii_lowercase());
            // The aliases rclone and AeroFTP accept name the same two schemes,
            // with or without credentials in the url.
            let scheme = match scheme.as_deref() {
                Some("http" | "webdav" | "dav") => Some("http"),
                Some("https" | "webdavs" | "davs") => Some("https"),
                _ => None,
            };
            if let Some(scheme) = scheme {
                options.insert(
                    "webdavScheme".into(),
                    serde_json::Value::String(scheme.to_string()),
                );
            }

            Ok(MappedProfile {
                protocol: "webdav".to_string(),
                provider_id: Some(provider_id.to_string()),
                host,
                port,
                username: get_str("user").unwrap_or("").to_string(),
                password: get_password("pass"),
                options: if options.is_empty() {
                    None
                } else {
                    Some(serde_json::Value::Object(options))
                },
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- Google Drive ----
        "drive" => Ok(MappedProfile {
            protocol: "googledrive".to_string(),
            provider_id: Some("googledrive".to_string()),
            host: "www.googleapis.com".to_string(),
            port: 443,
            username: account_name.clone(), // rclone doesn't store email for drive
            password: None,
            options: None,
            // rclone writes `root_folder_id =` blank for the account root (the
            // parser has already trimmed the value).
            initial_path: get_str("root_folder_id")
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            // Issue #214: import the OAuth token blob so the destination
            // device reconnects without a re-auth round-trip, symmetrically
            // with how `.aeroftp` exports carry credentials.
            oauth_token: get_str("token").and_then(rclone_token_to_aeroftp),
            jotta_refresh: None,
            proton_session: None,
            credential_warning: None,
        }),

        // ---- Google Photos ----
        "gphotos" | "googlephotos" => Ok(MappedProfile {
            protocol: "googlephotos".to_string(),
            provider_id: Some("googlephotos".to_string()),
            host: "photoslibrary.googleapis.com".to_string(),
            port: 443,
            username: account_name.clone(),
            password: None,
            options: None,
            initial_path: None,
            oauth_token: get_str("token").and_then(rclone_token_to_aeroftp),
            jotta_refresh: None,
            proton_session: None,
            credential_warning: None,
        }),

        // ---- Dropbox ----
        "dropbox" => Ok(MappedProfile {
            protocol: "dropbox".to_string(),
            provider_id: Some("dropbox".to_string()),
            host: "api.dropboxapi.com".to_string(),
            port: 443,
            username: account_name.clone(),
            password: None,
            options: None,
            initial_path: None,
            oauth_token: get_str("token").and_then(rclone_token_to_aeroftp),
            jotta_refresh: None,
            proton_session: None,
            credential_warning: None,
        }),

        // ---- OneDrive ----
        // A SharePoint document library: AeroFTP's OneDrive opens the signed-in
        // user's own drive (`/me/drive`), so the profile would read and write
        // there instead of in the library the remote names.
        "onedrive"
            if get_str("drive_type")
                .map(str::trim)
                .is_some_and(|t| t.eq_ignore_ascii_case("documentLibrary")) =>
        {
            Err(
                "onedrive remote opens a SharePoint document library, and AeroFTP's OneDrive \
                 opens the signed-in user's own drive"
                    .to_string(),
            )
        }
        "onedrive" => Ok(MappedProfile {
            protocol: "onedrive".to_string(),
            provider_id: Some("onedrive".to_string()),
            host: "graph.microsoft.com".to_string(),
            port: 443,
            username: account_name.clone(),
            password: None,
            // The drive the remote is bound to, which the export writes from
            // the same keys: without them the profile exported again gave
            // rclone a remote that fails with "unable to get drive_id".
            options: {
                let mut options = serde_json::Map::new();
                for key in ["drive_id", "drive_type", "region"] {
                    if let Some(value) = get_str(key).map(str::trim).filter(|v| !v.is_empty()) {
                        options.insert(key.into(), serde_json::Value::String(value.to_string()));
                    }
                }
                (!options.is_empty()).then_some(serde_json::Value::Object(options))
            },
            initial_path: None,
            oauth_token: get_str("token").and_then(rclone_token_to_aeroftp),
            jotta_refresh: None,
            proton_session: None,
            credential_warning: None,
        }),

        // ---- MEGA ----
        "mega" => Ok(MappedProfile {
            protocol: "mega".to_string(),
            provider_id: Some("mega".to_string()),
            host: "mega.nz".to_string(),
            port: 443,
            username: get_str("user").unwrap_or("").to_string(),
            password: get_password("pass"),
            options: None,
            initial_path: None,
            oauth_token: None,
            jotta_refresh: None,
            proton_session: None,
            credential_warning: None,
        }),

        // ---- Internxt ----
        // `email` + obscured `pass`, the pair AeroFTP signs in with. The host is
        // the one the GUI gives a new Internxt profile. After its own sign-in
        // rclone also stores `mnemonic` (obscured) and `token`: both are
        // ignored, since AeroFTP derives the mnemonic and a token at every
        // sign-in and keeps neither on disk.
        "internxt" => {
            let email = get_str("email").unwrap_or("").to_string();
            if email.is_empty() {
                return Err("internxt remote has no email".to_string());
            }
            Ok(MappedProfile {
                protocol: "internxt".to_string(),
                provider_id: Some("internxt".to_string()),
                host: "gateway.internxt.com".to_string(),
                port: 443,
                username: email,
                password: get_password("pass"),
                options: None,
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- Filen ----
        // rclone's `filen` backend stores `email` + obscured `password` +
        // obscured `api_key` (all three required), plus advanced keys it derives
        // during `rclone config` (`master_keys`, `auth_version`, ...). AeroFTP
        // needs the account password (it re-derives the master keys / E2E
        // material from it on connect) and can optionally take the CLI api_key,
        // which skips the /v3/login 2FA window (issue #230). We import both; the
        // advanced rclone keys are ignored because AeroFTP re-derives them. The
        // api_key lands in `options.filen_api_key`, which the save path relocates
        // to the vault under `filen_api_key_<id>`.
        "filen" => {
            let email = get_str("email").unwrap_or("").to_string();
            if email.is_empty() {
                return Err("filen remote has no email".to_string());
            }
            let mut options = serde_json::Map::new();
            if let Some(api_key) = get_password("api_key").filter(|k| !k.is_empty()) {
                options.insert("filen_api_key".into(), serde_json::Value::String(api_key));
            }
            Ok(MappedProfile {
                protocol: "filen".to_string(),
                provider_id: Some("filen".to_string()),
                host: "filen.io".to_string(),
                port: 443,
                username: email,
                password: get_password("password"),
                options: if options.is_empty() {
                    None
                } else {
                    Some(serde_json::Value::Object(options))
                },
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- Box ----
        "box" => Ok(MappedProfile {
            protocol: "box".to_string(),
            provider_id: Some("box".to_string()),
            host: "api.box.com".to_string(),
            port: 443,
            username: account_name.clone(),
            password: None,
            options: None,
            initial_path: None,
            oauth_token: get_str("token").and_then(rclone_token_to_aeroftp),
            jotta_refresh: None,
            proton_session: None,
            credential_warning: None,
        }),

        // ---- pCloud ----
        // rclone's pcloud `hostname` defaults to api.pcloud.com (US); only EU
        // accounts carry eapi.pcloud.com. Derive the region so the imported
        // profile dials the right API instead of silently defaulting to US.
        "pcloud" => {
            let hostname = get_str("hostname").unwrap_or("api.pcloud.com");
            let hostname = crate::bridge_shared::try_endpoint_host(hostname)
                .unwrap_or_else(|| hostname.to_string());
            let region = if hostname.eq_ignore_ascii_case("eapi.pcloud.com") {
                "eu"
            } else {
                "us"
            };
            let mut options = serde_json::Map::new();
            options.insert(
                "region".into(),
                serde_json::Value::String(region.to_string()),
            );
            Ok(MappedProfile {
                protocol: "pcloud".to_string(),
                provider_id: Some("pcloud".to_string()),
                host: hostname.to_string(),
                port: 443,
                username: account_name.clone(),
                password: None,
                options: Some(serde_json::Value::Object(options)),
                initial_path: None,
                // The connection takes the region from the token.
                oauth_token: get_str("token")
                    .and_then(rclone_token_to_aeroftp)
                    .map(|token| crate::providers::oauth2::token_json_with_region(&token, region)),
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- Azure Blob Storage ----
        "azureblob" => {
            let account = get_str("account").unwrap_or("").to_string();
            if account.is_empty() {
                return Err("azureblob remote has no account".to_string());
            }
            let mut options = serde_json::Map::new();
            if let Some(container) = get_str("container") {
                options.insert(
                    "bucket".into(),
                    serde_json::Value::String(container.to_string()),
                );
            }

            Ok(MappedProfile {
                protocol: "azure".to_string(),
                provider_id: Some("azure-blob".to_string()),
                host: format!("{}.blob.core.windows.net", account),
                port: 443,
                username: account,
                password: get_aeroftp_plain_secret("key", AEROFTP_OBSCURED_S3_AZURE_UNTIL),
                options: if options.is_empty() {
                    None
                } else {
                    Some(serde_json::Value::Object(options))
                },
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- OpenStack Swift ----
        "swift" => {
            let auth_url = get_str("auth").unwrap_or("").to_string();
            let host = auth_url.clone();
            let port = url::Url::parse(&auth_url)
                .ok()
                .and_then(|url| url.port_or_known_default())
                .unwrap_or(443);
            if host.is_empty() {
                return Err("swift remote has no auth URL".to_string());
            }

            let mut options = serde_json::Map::new();
            if let Some(container) = get_str("container") {
                options.insert(
                    "bucket".into(),
                    serde_json::Value::String(container.to_string()),
                );
            }
            if !auth_url.is_empty() {
                options.insert("endpoint".into(), serde_json::Value::String(auth_url));
            }
            if let Some(region) = get_str("region") {
                options.insert(
                    "region".into(),
                    serde_json::Value::String(region.to_string()),
                );
            }
            if let Some(tenant) = get_str("tenant").or(get_str("tenant_id")) {
                options.insert(
                    "tenant".into(),
                    serde_json::Value::String(tenant.to_string()),
                );
            }

            // Blomp's preset carries a fact about the service (its object store
            // answers in cleartext on 8080, `preset_publishes_cleartext_storage`),
            // so a Blomp remote must come back as Blomp, not as custom Swift.
            let provider_id = if url::Url::parse(&host)
                .ok()
                .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                .is_some_and(|h| h == "blomp.com" || h.ends_with(".blomp.com"))
            {
                "blomp"
            } else {
                "custom-swift"
            };
            Ok(MappedProfile {
                protocol: "swift".to_string(),
                provider_id: Some(provider_id.to_string()),
                host,
                port: u32::from(port),
                username: get_str("user").unwrap_or("").to_string(),
                password: get_aeroftp_plain_secret("key", AEROFTP_OBSCURED_SWIFT_UNTIL),
                options: if options.is_empty() {
                    None
                } else {
                    Some(serde_json::Value::Object(options))
                },
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- Yandex Disk ----
        // rclone's backend type is `yandex`; older configs and some forks used
        // `yandexdisk`. Accept both so a real `rclone config` remote imports.
        "yandex" | "yandexdisk" => Ok(MappedProfile {
            protocol: "yandexdisk".to_string(),
            provider_id: Some("yandex-disk".to_string()),
            host: "webdav.yandex.ru".to_string(),
            port: 443,
            username: account_name.clone(),
            password: None,
            options: None,
            initial_path: None,
            oauth_token: get_str("token").and_then(rclone_token_to_aeroftp),
            jotta_refresh: None,
            proton_session: None,
            credential_warning: None,
        }),

        // ---- Zoho WorkDrive ----
        // rclone's backend type is `zoho`. Region uses rclone's TLD slugs
        // (`com`, `com.au`); AeroFTP stores `us` / `au`. Map them so a
        // re-imported profile dials the same data centre it exported from.
        "zoho" => {
            let rclone_region = get_str("region").unwrap_or("com");
            let region = zoho_region_from_rclone(rclone_region);
            let mut options = serde_json::Map::new();
            options.insert("region".into(), serde_json::Value::String(region));
            if let Some(folder) = get_str("root_folder_id").filter(|s| !s.is_empty()) {
                options.insert(
                    "root_folder_id".into(),
                    serde_json::Value::String(folder.to_string()),
                );
            }
            Ok(MappedProfile {
                protocol: "zohoworkdrive".to_string(),
                provider_id: Some("zoho-workdrive".to_string()),
                host: "workdrive.zoho.com".to_string(),
                port: 443,
                username: account_name.clone(),
                password: None,
                options: Some(serde_json::Value::Object(options)),
                // rclone's root_folder_id is a workspace/privatespace id, not
                // an AeroFTP path. Putting it in initial_path made `ls /<id>`
                // fail after a re-import. The id lives only on options.
                initial_path: None,
                oauth_token: get_str("token").and_then(rclone_token_to_aeroftp),
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- Koofr ----
        "koofr" => Ok(MappedProfile {
            protocol: "koofr".to_string(),
            provider_id: Some("koofr".to_string()),
            host: get_str("endpoint")
                .unwrap_or("https://app.koofr.net")
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .to_string(),
            port: 443,
            username: get_str("user").unwrap_or("").to_string(),
            password: get_password("password"),
            options: None,
            initial_path: None,
            oauth_token: None,
            jotta_refresh: None,
            proton_session: None,
            credential_warning: None,
        }),

        // ---- Jottacloud ----
        "jottacloud" => Ok(MappedProfile {
            protocol: "jottacloud".to_string(),
            provider_id: Some("jottacloud".to_string()),
            host: "jottacloud.com".to_string(),
            port: 443,
            username: get_str("user").unwrap_or(account_name.as_str()).to_string(),
            password: None,
            options: None,
            initial_path: None,
            oauth_token: None,
            jotta_refresh: rclone_jotta_to_aeroftp(remote),
            proton_session: None,
            credential_warning: None,
        }),

        // ---- Backblaze B2 (native API v4) ----
        // rclone stores `account` as the applicationKeyId and `key` as the
        // applicationKey. We route them to the native AeroFTP B2 provider so
        // users get large-file workflow + server-side copy + version history
        // (the previous mapping went through the S3-compatible endpoint).
        "b2" => {
            let account = get_str("account").unwrap_or("").to_string();
            if account.is_empty() {
                return Err("b2 remote has no account".to_string());
            }

            let mut options = serde_json::Map::new();
            if let Some(bucket) = get_str("bucket") {
                options.insert(
                    "bucket".into(),
                    serde_json::Value::String(bucket.to_string()),
                );
            }

            Ok(MappedProfile {
                protocol: "backblaze".to_string(),
                provider_id: Some("backblaze-native".to_string()),
                host: "api.backblazeb2.com".to_string(),
                port: 443,
                username: account,
                password: get_plain_secret("key"),
                options: Some(serde_json::Value::Object(options)),
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- OpenDrive ----
        "opendrive" => Ok(MappedProfile {
            protocol: "opendrive".to_string(),
            provider_id: Some("opendrive".to_string()),
            host: "od.lk".to_string(),
            port: 443,
            username: get_str("username").unwrap_or("").to_string(),
            password: get_password("password"),
            options: None,
            initial_path: None,
            oauth_token: None,
            jotta_refresh: None,
            proton_session: None,
            credential_warning: None,
        }),

        // ---- Drime ----
        // `access_token` is the API token AeroFTP sends as a Bearer token.
        // AeroFTP opens the default workspace from its root, and rclone never
        // writes `workspace_id` or `root_folder_id` itself: a remote carrying
        // either was scoped by hand, and imported it would open other content.
        "drime" => {
            let token = get_plain_secret("access_token")
                .ok_or_else(|| "drime remote has no access_token".to_string())?;
            if get_str("workspace_id")
                .map(str::trim)
                .filter(|w| !w.is_empty() && *w != "0")
                .is_some()
            {
                return Err(
                    "drime remote sets workspace_id; AeroFTP opens the default workspace only"
                        .to_string(),
                );
            }
            if get_str("root_folder_id")
                .map(str::trim)
                .filter(|f| !f.is_empty())
                .is_some()
            {
                return Err(
                    "drime remote sets root_folder_id, which AeroFTP cannot open as a start folder"
                        .to_string(),
                );
            }
            Ok(MappedProfile {
                protocol: "drime".to_string(),
                provider_id: Some("drime".to_string()),
                host: "app.drime.cloud".to_string(),
                port: 443,
                username: "api-token".to_string(),
                password: Some(token),
                options: None,
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- kDrive ----
        // `token` holds only a static API token (a Bearer access_token with
        // no refresh_token and no real expiry). AeroFTP opens root ID 1.
        // rclone defaults to Private with the ID omitted.
        "kdrive" => {
            let drive_id = get_str("drive_id")
                .map(str::trim)
                .filter(|v| kdrive_is_ascii_decimal(v))
                .ok_or_else(|| {
                    "kdrive remote has no valid drive_id: a numeric Infomaniak drive ID is required"
                        .to_string()
                })?;
            if !kdrive_endpoint_is_default(get_str("endpoint")) {
                return Err(
                    "kdrive remote sets a non-default endpoint; AeroFTP calls api.infomaniak.com only"
                        .to_string(),
                );
            }
            if get_str("root_folder_id").map(str::trim).unwrap_or("") != KDRIVE_ROOT_FOLDER_ID {
                return Err(
                    "kdrive remote is not rooted at root_folder_id = 1: without it rclone opens \
                     the Private folder, while AeroFTP opens the whole drive root, so the \
                     profile would open different content than the remote names"
                        .to_string(),
                );
            }
            let token = kdrive_static_token_from_rclone(get_str("token").unwrap_or(""))?;
            Ok(MappedProfile {
                protocol: "kdrive".to_string(),
                provider_id: Some("kdrive".to_string()),
                host: KDRIVE_API_HOST.to_string(),
                port: 443,
                username: "api-token".to_string(),
                password: Some(token),
                // `bucket` repeats `drive_id`: the GUI's connect path reads
                // the bucket field as the drive ID while the CLI, MCP and
                // agent paths read `drive_id`.
                options: Some(serde_json::json!({
                    "drive_id": drive_id,
                    "bucket": drive_id,
                })),
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- Cloudinary ----
        // `cloud_name` lands where the app's form keeps it, `options.bucket`.
        // AeroFTP calls api.cloudinary.com only, so a remote pointed at another
        // regional endpoint through `upload_prefix` is refused.
        "cloudinary" => {
            let cloud_name = get_str("cloud_name")
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| "cloudinary remote has no cloud_name".to_string())?;
            let api_key = get_str("api_key")
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .ok_or_else(|| "cloudinary remote has no api_key".to_string())?;
            if get_str("upload_prefix")
                .map(|p| p.trim().trim_end_matches('/'))
                .is_some_and(|p| !p.is_empty() && p != "https://api.cloudinary.com")
            {
                return Err(
                    "cloudinary remote sets a custom upload_prefix; AeroFTP calls api.cloudinary.com only"
                        .to_string(),
                );
            }
            let api_secret = get_plain_secret("api_secret");
            if api_secret.is_none() {
                note("api_secret is missing; imported without it".to_string());
            }
            Ok(MappedProfile {
                protocol: "cloudinary".to_string(),
                provider_id: Some("cloudinary".to_string()),
                host: "api.cloudinary.com".to_string(),
                port: 443,
                username: api_key.to_string(),
                password: api_secret,
                options: Some(serde_json::json!({ "bucket": cloud_name })),
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- Dosya ----
        // `api_key` is the dos_ key AeroFTP sends as a Bearer token: rclone
        // marks it Sensitive, not IsPassword, so it is read as written. The
        // workspace goes where the connection form keeps it (`bucket`); an
        // empty one means "the only workspace the key reaches" on both sides.
        "dosya" => {
            let api_key = get_plain_secret("api_key")
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .ok_or_else(|| "dosya remote has no api_key".to_string())?;
            if get_str("api_url")
                .map(|u| u.trim().trim_end_matches('/'))
                .is_some_and(|u| !u.is_empty() && u != "https://api.dosya.dev")
            {
                return Err(
                    "dosya remote sets a custom api_url; AeroFTP calls api.dosya.dev only"
                        .to_string(),
                );
            }
            let workspace = get_str("workspace_id")
                .map(str::trim)
                .filter(|w| !w.is_empty());
            Ok(MappedProfile {
                protocol: "dosya".to_string(),
                provider_id: Some("dosya".to_string()),
                host: crate::providers::dosya::DOSYA_API_HOST.to_string(),
                port: 443,
                // The key is the password; the GUI asks every profile for a
                // user, so the API profiles carry a fixed placeholder.
                username: "api-key".to_string(),
                password: Some(api_key),
                options: workspace.map(|w| serde_json::json!({ "bucket": w })),
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- ImageKit ----
        // The URL endpoint becomes the profile's "URL Endpoint ID", which takes
        // the whole URL. The public key AeroFTP does not use is kept, so the
        // profile can be exported back to rclone, which requires it.
        "imagekit" => {
            let endpoint = get_str("endpoint")
                .map(|e| e.trim().trim_end_matches('/'))
                .filter(|e| !e.is_empty())
                .ok_or_else(|| "imagekit remote has no endpoint".to_string())?;
            let public_key = get_str("public_key")
                .map(str::trim)
                .filter(|k| !k.is_empty());
            if public_key.is_none() {
                note(match source {
                    ImportSourceKind::RcloneFile => {
                        "public_key is missing: AeroFTP does not need it, but exporting \
                         this profile back to rclone does"
                            .to_string()
                    }
                    ImportSourceKind::Template => {
                        "public_key is missing: AeroFTP does not need it, but re-exporting \
                         this profile does"
                            .to_string()
                    }
                });
            }
            let options = public_key.map(|k| serde_json::json!({ "imagekit_public_key": k }));
            let private_key = get_plain_secret("private_key");
            if private_key.is_none() {
                note("private_key is missing; imported without it".to_string());
            }
            Ok(MappedProfile {
                protocol: "imagekit".to_string(),
                provider_id: Some("imagekit".to_string()),
                host: "api.imagekit.io".to_string(),
                port: 443,
                username: endpoint.to_string(),
                password: private_key,
                options,
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: None,
                credential_warning: None,
            })
        }

        // ---- Proton Drive ----
        // The account password (and mailbox password, 2FA seed) is never
        // imported: the native client signs in through Proton's browser page
        // and never holds one. The cached session rclone keeps comes along,
        // so the profile connects at once; from then on the two share it, and
        // Proton rotates the refresh token, so the first to refresh keeps the
        // session (rclone then logs in again with its password, AeroFTP asks
        // for a new sign-in).
        "protondrive" => {
            let mode = imported_proton_mode();
            let session = (mode == "native")
                .then(|| rclone_proton_session_to_aeroftp(remote))
                .flatten();
            let warning = if mode != "native" {
                Some(match source {
                    ImportSourceKind::RcloneFile => {
                        "this build reaches Proton Drive through the official CLI: sign in with `proton-drive auth login`; rclone's saved session was left out"
                    }
                    ImportSourceKind::Template => {
                        "this build reaches Proton Drive through the official CLI: sign in with `proton-drive auth login`; the saved session in the template was left out"
                    }
                })
            } else if session.is_some() {
                // Said by the writer once the session is stored
                // ([`RCLONE_SESSION_SHARED`]), never here: the import may keep
                // it out, and the profile then signs in again.
                None
            } else {
                Some(concat!(
                    "the remote holds no complete saved session: after the import, ",
                    crate::providers::proton_sign_in_hint!()
                ))
            };
            Ok(MappedProfile {
                protocol: "proton".to_string(),
                provider_id: None,
                host: "drive.proton.me".to_string(),
                port: 443,
                username: get_str("username")
                    .unwrap_or(account_name.as_str())
                    .to_string(),
                password: None,
                options: Some(serde_json::json!({ "proton_mode": mode })),
                initial_path: None,
                oauth_token: None,
                jotta_refresh: None,
                proton_session: session,
                credential_warning: warning.map(str::to_string),
            })
        }

        // ---- FileLu ----
        // The remote holds the FileLu Rclone key, which rclone sends to
        // filelu.com/rclone. AeroFTP signs in to filelu.com/api with the
        // account's Developer API key, a different key the remote does not hold.
        "filelu" => Err(match source {
            ImportSourceKind::RcloneFile => {
                "filelu remote holds the FileLu Rclone key, not the Developer API key \
                 AeroFTP signs in with (Account Settings)"
                    .to_string()
            }
            ImportSourceKind::Template => {
                "filelu block holds an external bridge key, not the Developer API key \
                 AeroFTP signs in with (Account Settings)"
                    .to_string()
            }
        }),

        // Unsupported backend types: skip gracefully
        _ => Err(match source {
            ImportSourceKind::RcloneFile => format!(
                "unsupported rclone type: {}",
                crate::bridge_shared::sanitize_warning_name(&rclone_type, "unknown")
            ),
            ImportSourceKind::Template => format!(
                "unsupported template backend type: {}",
                crate::bridge_shared::sanitize_warning_name(&rclone_type, "unknown")
            ),
        }),
    };
    let mut mapped = mapped?;
    if !mapped.host.is_empty() {
        let host_only = matches!(mapped.protocol.as_str(), "ftp" | "ftps" | "sftp");
        mapped.host = if host_only {
            let cleaned = crate::bridge_shared::try_hostname_field(&mapped.host)
                .ok_or_else(|| format!("{rclone_type} host is not a valid endpoint"))?;
            let (host, inline_port) = crate::bridge_shared::split_host_port(&cleaned)
                .ok_or_else(|| format!("{rclone_type} host is not a valid endpoint"))?;
            if remote.get("port").is_none() {
                if let Some(port) = inline_port {
                    mapped.port = u32::from(port);
                }
            }
            Some(host)
        } else if mapped.protocol == "swift" {
            crate::bridge_shared::endpoint_without_secrets(&mapped.host)
        } else {
            crate::bridge_shared::try_endpoint_host(&mapped.host)
        }
        .ok_or_else(|| format!("{rclone_type} host is not a valid endpoint"))?;
    }
    if let Some(serde_json::Value::String(endpoint)) = mapped
        .options
        .as_mut()
        .and_then(|options| options.get_mut("endpoint"))
    {
        *endpoint = crate::bridge_shared::endpoint_without_secrets(endpoint)
            .ok_or_else(|| format!("{rclone_type} endpoint is not valid"))?;
    }
    if mapped.protocol == "imagekit" {
        mapped.username = crate::bridge_shared::endpoint_without_secrets(&mapped.username)
            .ok_or_else(|| "imagekit endpoint is not valid".to_string())?;
    }
    // The way back of the export's certificate switch: the FTP backend's own
    // `no_check_certificate`, the `override.` form the export writes for the
    // backends without one, and the bare key older AeroFTP files carry. Without
    // it a profile that only connects with verification off came back
    // verifying. In a file AeroFTP did not write, the bare key counts only
    // where rclone reads it (FTP): a WebDAV, S3 or Swift remote holding it is
    // verified by rclone ([`RCLONE_OVERRIDE_NO_CHECK_CERT`]), and turning the
    // check off on import exposed its credentials to a man in the middle.
    let check_off = |k: &str| get_str(k).and_then(rclone_bool).unwrap_or(false);
    let bare_key_counts = rclone_type == "ftp" || aeroftp_export.is_some();
    let cert_check_off = check_off("override.no_check_certificate")
        || (bare_key_counts && check_off("no_check_certificate"));
    if cert_check_off && matches!(rclone_type.as_str(), "ftp" | "webdav" | "s3" | "swift") {
        let options = mapped
            .options
            .get_or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let Some(map) = options.as_object_mut() {
            map.insert("verifyCert".into(), serde_json::Value::Bool(false));
        }
    }
    Ok(with_credential_notes(mapped, credential_notes.into_inner()))
}

/// Map AeroFTP's Zoho region slug to rclone's `zoho` backend `region`.
///
/// rclone interpolates the value as the TLD in `https://accounts.zoho.{region}`
/// (see `setupRegion` in rclone's zoho backend). Documented examples are
/// `com` / `eu` / `in` / `jp` / `com.cn` / `com.au`. `uk`, `sa`, and `ae`
/// fit the same template and are real Zoho data centres, so they are
/// emitted. Canada lives at `zohocloud.ca`, which that template cannot
/// express: return `None` rather than a host rclone will never reach.
/// Unknown slugs are also `None` so we never write `region = garbage`.
fn zoho_region_to_rclone(region: &str) -> Option<String> {
    match region.trim().to_ascii_lowercase().as_str() {
        "" | "us" | "com" => Some("com".into()),
        "au" | "com.au" => Some("com.au".into()),
        "cn" | "com.cn" => Some("com.cn".into()),
        "eu" | "in" | "jp" | "uk" | "sa" | "ae" => Some(region.trim().to_ascii_lowercase()),
        // `ca` / `zohocloud.ca`: rclone would build accounts.zoho.ca.
        _ => None,
    }
}

/// Inverse of [`zoho_region_to_rclone`]: rclone TLD -> AeroFTP slug.
fn zoho_region_from_rclone(region: &str) -> String {
    match region.trim().to_ascii_lowercase().as_str() {
        "" | "com" | "us" => "us".into(),
        "com.au" | "au" => "au".into(),
        "com.cn" | "cn" => "cn".into(),
        other => other.to_string(),
    }
}

/// Whether `name` is made only of the characters rclone allows in a remote
/// name (`[A-Za-z0-9_.+@ -]`, ASCII). Such a text names a section and carries
/// no parameter, so a message may repeat it.
fn is_rclone_remote_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '@' | ' ' | '-'))
}

fn parse_crypt_remote_target(remote_target: &str) -> (String, Option<String>) {
    if let Some((base, subpath)) = remote_target.split_once(':') {
        let normalized = subpath.trim_end().trim_start_matches('/');
        let initial_path = if normalized.is_empty() {
            None
        } else {
            Some(format!("/{}", normalized))
        };
        (base.trim().to_string(), initial_path)
    } else {
        (remote_target.trim().to_string(), None)
    }
}

/// The target a crypt's `remote = <name>:<path>` means once every `alias`
/// remote in front of it is replaced by what it points at: `alias:sub` is
/// `<the alias's remote>/sub`. This exporter writes a crypt over an alias for
/// a profile that starts in a subfolder or pins a bucket, so its own export
/// imports only with this. A target that is not an alias comes back as it
/// is; a chain that does not end is refused with the crypt.
fn resolve_alias_target(
    remote_target: &str,
    sections: &HashMap<String, RcloneRemote>,
) -> Result<String, String> {
    let mut target = remote_target.to_string();
    for _ in 0..8 {
        let Some((name, sub)) = target.split_once(':') else {
            return Ok(target);
        };
        let Some(alias) = sections
            .get(name.trim())
            .filter(|section| section.get("type").map(|t| t.trim()) == Some("alias"))
        else {
            return Ok(target);
        };
        let inner = alias.get("remote").map(|r| r.trim()).unwrap_or("");
        if inner.is_empty() {
            let safe_name =
                crate::bridge_shared::sanitize_warning_name(name.trim(), "rclone remote");
            return Err(format!("the alias '{safe_name}' points at no remote"));
        }
        let sub = sub.trim_end().trim_start_matches('/');
        target = if sub.is_empty() {
            inner.to_string()
        } else if inner.ends_with(':') || inner.ends_with('/') {
            format!("{inner}{sub}")
        } else {
            format!("{inner}/{sub}")
        };
    }
    Err("a chain of alias remotes that does not end".to_string())
}

/// An rclone `alias` remote: its target remote, opened at a folder. It maps to
/// the target's profile with that folder as the start (a bucket for S3), so a
/// remote someone pointed at `nas:/team` arrives as a profile that opens in
/// `/team`. Reported as an unsupported type before, which dropped every start
/// folder and pinned bucket AeroFTP's own export carries this way (measured on
/// 2026-11-06: 49 alias remotes in one export of 118 profiles).
fn map_alias_remote(
    name: &str,
    remote: &RcloneRemote,
    sections: &HashMap<String, RcloneRemote>,
    aeroftp_export: Option<AeroftpExport>,
    source: ImportSourceKind,
) -> Result<(MappedProfile, String), String> {
    let target = remote
        .get("remote")
        .map(|r| r.trim())
        .filter(|r| !r.is_empty())
        .ok_or_else(|| "alias remote points at no remote".to_string())?;
    let resolved = resolve_alias_target(target, sections)?;
    let Some((base, path)) = resolved.split_once(':') else {
        return Err("alias remote points at a local folder, which is not a server".to_string());
    };
    let base = base.trim();
    // rclone also takes an on-the-fly backend (`:s3,...:bucket`) and a
    // connection string (`mys3,secret_access_key=...:bucket`) here. Their
    // parameters can be secrets, so the reason names at most the remote in
    // front of them, as for a crypt ([`map_crypt_remote`]); echoed whole, the
    // secret reached the import report.
    if base.is_empty() {
        return Err(
            "alias remote opens an on-the-fly backend, which AeroFTP cannot carry".to_string(),
        );
    }
    if let Some((named, _parameters)) = base.split_once(',') {
        return Err(if is_rclone_remote_name(named) {
            format!(
                "alias remote opens '{named}' with connection-string parameters, which AeroFTP cannot carry"
            )
        } else {
            "alias remote opens a backend with connection-string parameters, which AeroFTP cannot carry"
                .to_string()
        });
    }
    if !is_rclone_remote_name(base) {
        return Err("alias remote points at a target that is not a named remote".to_string());
    }
    let base_remote = sections
        .get(base)
        .ok_or_else(|| format!("alias remote points at '{base}', which is not in this file"))?;
    if base_remote.get("type").map(|t| t.trim()) == Some("crypt") {
        return Err(format!(
            "alias remote opens the crypt remote '{base}', which imports on its own"
        ));
    }
    let mut mapped = map_remote(name, base_remote, aeroftp_export, source)?;
    let alias_has_path = !path.trim_end().trim_matches('/').is_empty();
    // A Drive remote rooted at a folder id (`root_folder_id`, which the profile
    // keeps as its start) reads the alias path under that folder; written as a
    // path it opened at the account root instead.
    if mapped.protocol == "googledrive"
        && mapped
            .initial_path
            .as_deref()
            .is_some_and(|root| !root.is_empty())
        && alias_has_path
    {
        return Err(format!(
            "alias remote opens a folder inside the Drive folder '{base}' is rooted at \
             (root_folder_id), which AeroFTP cannot address by path"
        ));
    }
    apply_rclone_start_folder(&mut mapped, path, Some(base_remote))?;
    Ok((mapped, base.to_string()))
}

/// The start folder AeroFTP opens for the path of an rclone sftp target
/// (`nas:<path>`): `/docs` for `/docs`, `~/docs` for `docs`, `/` for `/`, and
/// none, the login folder, for an empty path ([`apply_rclone_start_folder`]).
fn sftp_start_folder(path: &str) -> Option<String> {
    let path = path.trim_end();
    let kept = path.trim_end_matches('/');
    if kept.starts_with('/') {
        Some(kept.to_string())
    } else if !kept.is_empty() {
        Some(format!("~/{kept}"))
    } else if path.starts_with('/') {
        Some("/".to_string())
    } else {
        None
    }
}

/// Make the folder an alias opens the profile's start: the bucket and the
/// path under it for S3, the absolute folder for SFTP (`nas:/abs`), and a
/// path under the URL's collection for WebDAV, whose start folder is a path
/// on the server. Elsewhere the alias path is under the account root.
fn apply_rclone_start_folder(
    mapped: &mut MappedProfile,
    path: &str,
    base: Option<&RcloneRemote>,
) -> Result<(), String> {
    // rclone's sftp reads `nas:docs` from the login folder and `nas:/docs`
    // from the root. AeroFTP opens a start folder without a leading `/` from
    // the root too, so a folder under the login one is written `~/docs`, the
    // form the provider resolves against it; `nas:/` is the root, which
    // AeroFTP opens for a start folder of `/` (no start folder is the login
    // folder). A space after the `:` is part of the folder rclone opens
    // (`nas: docs` is ` docs`, measured with rclone v1.75.2); its config
    // drops only the trailing ones, with the rest of the value.
    if mapped.protocol == "sftp" {
        if let Some(start) = sftp_start_folder(path) {
            mapped.initial_path = Some(start);
        }
        return Ok(());
    }
    let rel = path.trim_end().trim_matches('/');
    if rel.is_empty() {
        return Ok(());
    }
    if mapped.protocol == "kdrive" {
        kdrive_folder_rclone_names_alike(base, rel)?;
    } else if mapped.protocol == "dosya" {
        dosya_folder_rclone_names_alike(base, rel)?;
    }
    let options = mapped
        .options
        .get_or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let start = match mapped.protocol.as_str() {
        // Swift and Azure containers and B2 buckets sit where an S3 bucket
        // does. rclone has no bucket key for these backends (a `container`
        // line is ignored), so the first segment of the path IS the bucket
        // rclone opens, even when the section names one.
        "s3" | "swift" | "azure" | "backblaze" => {
            let (bucket, rest) = rel.split_once('/').unwrap_or((rel, ""));
            if let Some(map) = options.as_object_mut() {
                map.insert(
                    "bucket".into(),
                    serde_json::Value::String(bucket.to_string()),
                );
            }
            rest.trim_matches('/').to_string()
        }
        // WebDAV profiles keep their collection path on `options.basePath`
        // (applied once to `WebDavConfig.url`), so the alias start folder
        // stays relative to that collection instead of duplicating `basePath`.
        _ => rel.to_string(),
    };
    if !start.is_empty() {
        mapped.initial_path = Some(format!("/{start}"));
    }
    Ok(())
}

fn map_crypt_remote(
    name: &str,
    remote: &RcloneRemote,
    sections: &HashMap<String, RcloneRemote>,
    aeroftp_export: Option<AeroftpExport>,
    source: ImportSourceKind,
) -> Result<(MappedProfile, String), String> {
    let remote_target = remote
        .get("remote")
        .map(|v| v.trim().to_string())
        .unwrap_or_default();
    if remote_target.is_empty() {
        return Err("crypt remote has no remote to wrap".to_string());
    }
    let remote_target = resolve_alias_target(&remote_target, sections)?;

    if remote_target.starts_with(':') {
        return Err(
            "crypt remote wraps an on-the-fly backend, which AeroFTP cannot carry".to_string(),
        );
    }
    let (base_remote_name, crypt_subpath) = parse_crypt_remote_target(&remote_target);
    // rclone also takes a connection string (`mys3,secret_access_key=...:bucket`),
    // an on-the-fly backend (`:s3,...:bucket`) and a local path here. Their
    // parameters can be secrets and AeroFTP has nowhere to keep them, so such a
    // crypt is not imported, and the reason names at most the remote in front
    // of the parameters, never the parameters.
    if let Some((named, _parameters)) = base_remote_name.split_once(',') {
        return Err(if is_rclone_remote_name(named) {
            format!(
                "crypt remote wraps '{}' with connection-string parameters, which AeroFTP cannot carry",
                named
            )
        } else {
            "crypt remote wraps a backend with connection-string parameters, which AeroFTP cannot carry"
                .to_string()
        });
    }
    if !is_rclone_remote_name(&base_remote_name) {
        return Err(
            "crypt remote wraps a local path or another target that is not a named remote, \
             which AeroFTP cannot carry"
                .to_string(),
        );
    }
    let base_remote = sections.get(&base_remote_name).ok_or_else(|| {
        format!(
            "crypt remote wraps '{}', which is not in this file",
            base_remote_name
        )
    })?;
    let mut mapped = map_remote(&base_remote_name, base_remote, aeroftp_export, source)
        .map_err(|e| format!("crypt remote wraps '{}': {}", base_remote_name, e))?;

    let get_str = |k: &str| remote.get(k).map(|s| s.as_str());
    // `password` and `password2` are `IsPassword` fields. A crypt remote whose
    // password or salt could not reveal is not imported: the overlay would be
    // enabled with a key derived from something else, and an unreadable salt
    // left out would select the default salt, so files would read as noise.
    let password = match rclone_password_field(remote, "password") {
        RcloneSecretField::Absent => None,
        RcloneSecretField::Revealed(password) => Some(password),
        RcloneSecretField::Empty => return Err(match source {
            ImportSourceKind::RcloneFile => {
                "crypt remote's password is empty (rclone then encrypts with an all-zero key), \
                     and AeroFTP's crypt overlay requires a password"
                    .to_string()
            }
            ImportSourceKind::Template => {
                "encrypted block's password is empty (an empty password selects an all-zero key), \
                     and AeroFTP's crypt overlay requires a password"
                    .to_string()
            }
        }),
        RcloneSecretField::Unreadable(why) => {
            return Err(match source {
                ImportSourceKind::RcloneFile => format!(
                    "crypt remote's password does not reveal as an rclone-obscured password ({why})"
                ),
                ImportSourceKind::Template => {
                    format!("encrypted block's password is not a valid obfuscated password ({why})")
                }
            })
        }
    };
    let salt = match rclone_password_field(remote, "password2") {
        RcloneSecretField::Absent | RcloneSecretField::Empty => None,
        RcloneSecretField::Revealed(salt) => Some(salt),
        RcloneSecretField::Unreadable(why) => {
            return Err(match source {
                ImportSourceKind::RcloneFile => format!(
                    "crypt remote's password2 (the salt) does not reveal as an rclone-obscured \
                     password ({why}); without it the overlay would use rclone's default salt"
                ),
                ImportSourceKind::Template => format!(
                    "encrypted block's password2 (the salt) is not a valid obfuscated \
                     password ({why}); without it the overlay would use the default encryption salt"
                ),
            })
        }
    };

    let mut options = match mapped.options.take() {
        Some(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };

    options.insert("rcloneCryptEnabled".into(), serde_json::Value::Bool(true));
    options.insert(
        "rcloneCryptRemote".into(),
        serde_json::Value::String(remote_target.clone()),
    );
    options.insert(
        "rcloneCryptOverlayName".into(),
        serde_json::Value::String(name.to_string()),
    );

    if let Some(pw) = password {
        options.insert("rcloneCryptPassword".into(), serde_json::Value::String(pw));
    }
    if let Some(pw2) = salt {
        options.insert(
            "rcloneCryptPassword2".into(),
            serde_json::Value::String(pw2),
        );
    }
    if let Some(mode) = get_str("filename_encryption") {
        options.insert(
            "rcloneCryptFilenameEncryption".into(),
            serde_json::Value::String(mode.to_string()),
        );
    }
    if let Some(dir_enc) = get_str("directory_name_encryption").and_then(rclone_bool) {
        options.insert(
            "rcloneCryptDirectoryNameEncryption".into(),
            serde_json::Value::Bool(dir_enc),
        );
    }

    mapped.options = Some(serde_json::Value::Object(options));

    // rclone's sftp opens `nas:docs` under the login folder and `nas:/docs`
    // from the root, as an alias does ([`apply_rclone_start_folder`]); the
    // folder is also the overlay's scope. Read from the root like the other
    // backends, `nas: docs` became `/ docs`, another folder, where files were
    // encrypted with the right key and rclone never looked.
    if mapped.protocol == "sftp" {
        let raw = remote_target.split_once(':').map_or("", |(_, path)| path);
        apply_rclone_start_folder(&mut mapped, raw, None)?;
        // `nas:` names the login folder too. No start folder opens it, but the
        // scope falls back to the start folder, and an empty scope is the
        // whole remote from the root, where rclone wrote nothing.
        if mapped.initial_path.is_none() {
            mapped.initial_path = Some("~".to_string());
        }
    } else if crypt_subpath.is_some() {
        let folder = crypt_subpath.as_deref().unwrap_or("");
        match mapped.protocol.as_str() {
            "kdrive" => kdrive_folder_rclone_names_alike(Some(base_remote), folder),
            "dosya" => dosya_folder_rclone_names_alike(Some(base_remote), folder),
            _ => Ok(()),
        }
        .map_err(|e| format!("crypt remote wraps '{base_remote_name}': {e}"))?;
        mapped.initial_path = crypt_subpath;
    }

    Ok((mapped, base_remote_name))
}

struct WebDavUrlParts {
    host: String,
    base_path: String,
    port: u32,
    userinfo_user: Option<String>,
    userinfo_pass: Option<String>,
    sanitized_url: String,
}

/// Percent-decode an RFC 3986 userinfo component, decoding valid `%XX` UTF-8
/// sequences while keeping invalid escapes (such as `%ZZ`, incomplete `%2`, or
/// invalid UTF-8 byte sequences) literally as written.
fn percent_decode_userinfo_lossless(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let run_start = i;
            let mut run_bytes = Vec::new();
            while i + 2 < bytes.len() && bytes[i] == b'%' {
                let Some(hi) = (bytes[i + 1] as char).to_digit(16) else {
                    break;
                };
                let Some(lo) = (bytes[i + 2] as char).to_digit(16) else {
                    break;
                };
                run_bytes.push(((hi << 4) | lo) as u8);
                i += 3;
            }
            if run_bytes.is_empty() {
                out.push('%');
                i += 1;
                continue;
            }
            let mut pos = 0;
            while pos < run_bytes.len() {
                match std::str::from_utf8(&run_bytes[pos..]) {
                    Ok(valid) => {
                        out.push_str(valid);
                        break;
                    }
                    Err(err) => {
                        let valid_up_to = err.valid_up_to();
                        if valid_up_to > 0 {
                            let valid = std::str::from_utf8(&run_bytes[pos..pos + valid_up_to])
                                .expect("valid_up_to prefix must be valid UTF-8");
                            out.push_str(valid);
                            pos += valid_up_to;
                        }
                        let bad_len = err.error_len().unwrap_or(run_bytes.len() - pos);
                        let raw_start = run_start + pos * 3;
                        let raw_end = run_start + (pos + bad_len) * 3;
                        out.push_str(&raw[raw_start..raw_end]);
                        pos += bad_len;
                    }
                }
            }
        } else {
            let ch = raw[i..].chars().next().expect("valid utf8 boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

enum AuthorityPrefix<'a> {
    Scheme { lower: String, rest: &'a str },
    SchemeRelative { rest: &'a str },
    None { rest: &'a str },
}

/// Split an RFC 3986 scheme prefix (`scheme://`) or scheme-relative `//` off
/// an authority-bearing URL/host string so userinfo detection and WebDAV URL
/// parsing share the exact same scheme/authority boundary rules.
/// `raw` split at an `http://` or `https://` scheme written in any case: the
/// scheme lowercased, the rest as written. `None` when it names neither.
/// Import and export read schemes through this one helper, so
/// `HTTPS://S3.IAD.CORITAN.COM:7337` is neither kept in a host nor given a
/// second scheme.
fn http_scheme_of(raw: &str) -> Option<(&'static str, &str)> {
    ["https://", "http://"].into_iter().find_map(|scheme| {
        raw.get(..scheme.len())
            .filter(|head| head.eq_ignore_ascii_case(scheme))
            .map(|_| (scheme, &raw[scheme.len()..]))
    })
}

/// `raw` as an http(s) URL: a scheme in any case is written lowercase, a bare
/// host is given `https://`.
fn with_http_scheme(raw: &str) -> String {
    match http_scheme_of(raw) {
        Some((scheme, rest)) => format!("{scheme}{rest}"),
        None => format!("https://{raw}"),
    }
}

fn endpoint_address(raw: &str) -> Option<(String, Option<u16>)> {
    let parts = crate::bridge_shared::split_endpoint(raw)?;
    crate::bridge_shared::split_host_port(parts.host_port)
}

/// Insert a separate profile port before the path without reserializing
/// escaped paths, query strings or templates. An explicit port always wins,
/// even an explicit default (which a URL parser would erase).
fn profile_url(raw: &str, port: u32, fallback_scheme: &str) -> String {
    let (scheme, rest) = http_scheme_of(raw).map_or((fallback_scheme, raw), |(scheme, rest)| {
        (scheme.trim_end_matches("://"), rest)
    });
    let default = if scheme == "http" { 80 } else { 443 };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(end);
    if port != 0 && port != default {
        if let Some((host, None)) = crate::bridge_shared::split_host_port(authority) {
            return format!("{scheme}://{host}:{port}{suffix}");
        }
    }
    format!("{scheme}://{rest}")
}

fn s3_export_cleartext_allowed(options: Option<&serde_json::Value>) -> bool {
    crate::providers::types::s3_cleartext_allowed(&crate::cleartext_consent::loaded_option(
        options,
        "allow_cleartext_endpoint",
    ))
}

fn swift_export_cleartext_allowed(options: Option<&serde_json::Value>) -> bool {
    crate::cleartext_consent::loaded_option(options, "allow_cleartext_auth")
        .get("allow_cleartext_auth")
        .is_some_and(|value| value == "true")
}

fn s3_profile_url(raw: &str, port: u32) -> String {
    let configured = u16::try_from(port).ok().filter(|p| *p != 0);
    let scheme = endpoint_address(raw).map_or("https", |(host, inline)| {
        crate::providers::types::infer_s3_endpoint_scheme(&host, inline.or(configured))
    });
    profile_url(raw.trim_end_matches('/'), port, scheme)
}

fn split_authority_prefix(trimmed: &str) -> AuthorityPrefix<'_> {
    if let Some(pos) = trimmed.find("://") {
        let scheme = &trimmed[..pos];
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme[1..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if valid_scheme {
            return AuthorityPrefix::Scheme {
                lower: scheme.to_ascii_lowercase(),
                rest: &trimmed[pos + 3..],
            };
        }
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        return AuthorityPrefix::SchemeRelative { rest };
    }
    AuthorityPrefix::None { rest: trimmed }
}

/// Return true when a host- or endpoint-like field carries an `@` before the
/// host (in its authority component), while allowing `@` in a path such as
/// `https://s3.example.test/@public`.
fn host_field_carries_userinfo(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let without_scheme = match split_authority_prefix(trimmed) {
        AuthorityPrefix::Scheme { rest, .. }
        | AuthorityPrefix::SchemeRelative { rest }
        | AuthorityPrefix::None { rest } => rest,
    };
    let authority = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    authority.contains('@')
}

fn parse_webdav_url_parts(url: &str) -> WebDavUrlParts {
    let trimmed = url.trim();
    let (scheme_prefix, without_scheme, is_https) = match split_authority_prefix(trimmed) {
        AuthorityPrefix::Scheme { lower, rest } => match lower.as_str() {
            "https" | "webdavs" | "davs" => ("https://".to_string(), rest, true),
            "http" | "webdav" | "dav" => ("http://".to_string(), rest, false),
            other => (format!("{other}://"), rest, false),
        },
        AuthorityPrefix::SchemeRelative { rest } | AuthorityPrefix::None { rest } => {
            (String::new(), rest, false)
        }
    };

    // A query or fragment with no path before it (`https://h?tenant=alice`)
    // is kept on the root path (`/?tenant=alice`): it can select the
    // collection, and dropping it opened the default one.
    let (authority, path) = match without_scheme.find(['/', '?', '#']) {
        Some(i) if without_scheme.as_bytes()[i] == b'/' => {
            (&without_scheme[..i], without_scheme[i..].to_string())
        }
        Some(i) => (&without_scheme[..i], format!("/{}", &without_scheme[i..])),
        None => (without_scheme, String::new()),
    };

    let (userinfo, host_port) = match authority.rfind('@') {
        Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
        None => (None, authority),
    };

    let decode_part = |s: &str| (!s.is_empty()).then(|| percent_decode_userinfo_lossless(s));
    let (userinfo_user, userinfo_pass) = match userinfo {
        Some(info) => match info.split_once(':') {
            Some((u, p)) => (decode_part(u), decode_part(p)),
            None => (decode_part(info), None),
        },
        None => (None, None),
    };

    let default_port = if is_https { 443 } else { 80 };
    let (host, port) = if host_port.starts_with('[') {
        if let Some(bracket_end) = host_port.find(']') {
            let suffix = &host_port[bracket_end + 1..];
            if let Some(port_str) = suffix.strip_prefix(':') {
                let port = port_str.parse::<u32>().unwrap_or(default_port);
                (host_port[..=bracket_end].to_string(), port)
            } else {
                (host_port.to_string(), default_port)
            }
        } else {
            (host_port.to_string(), default_port)
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => {
                let port = p.parse::<u32>().unwrap_or(default_port);
                (h.to_string(), port)
            }
            _ => (host_port.to_string(), default_port),
        }
    };

    let sanitized_url = format!("{}{}{}", scheme_prefix, host_port, path);
    WebDavUrlParts {
        host,
        base_path: path,
        port,
        userinfo_user,
        userinfo_pass,
        sanitized_url,
    }
}

/// Parse a WebDAV URL into (host, basePath, port), never leaking userinfo into host.
fn parse_webdav_url(url: &str) -> (String, String, u32) {
    let parts = parse_webdav_url_parts(url);
    (parts.host, parts.base_path, parts.port)
}

// ============ Default config path detection ============

/// Returns the default rclone.conf path for the current platform.
pub fn default_rclone_config_path() -> Option<PathBuf> {
    // rclone uses $RCLONE_CONFIG env var first
    if let Ok(path) = std::env::var("RCLONE_CONFIG") {
        let p = PathBuf::from(&path);
        if p.exists() {
            return Some(p);
        }
    }

    // Try `rclone config file` command output (most reliable).
    // #351: hidden_command avoids a console window flash on Windows.
    if let Ok(output) = crate::hidden_command("rclone")
        .args(["config", "file"])
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            // Output is like: "Configuration file is stored at:\n/path/to/rclone.conf\n"
            for line in stdout.lines() {
                let line = line.trim();
                if line.ends_with("rclone.conf") || line.ends_with("rclone.conf\"") {
                    let path = PathBuf::from(line.trim_matches('"'));
                    if path.exists() {
                        return Some(path);
                    }
                }
            }
        }
    }

    // Platform-specific defaults
    #[cfg(target_os = "linux")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let path = PathBuf::from(home).join(".config/rclone/rclone.conf");
            if path.exists() {
                return Some(path);
            }
        }
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let path = PathBuf::from(xdg).join("rclone/rclone.conf");
            if path.exists() {
                return Some(path);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let path = PathBuf::from(home).join(".config/rclone/rclone.conf");
            if path.exists() {
                return Some(path);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let path = PathBuf::from(appdata).join("rclone/rclone.conf");
            if path.exists() {
                return Some(path);
            }
        }
    }

    None
}

// ============ Public API ============

/// Result of importing rclone config.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RcloneImportResult {
    pub servers: Vec<ServerProfileExport>,
    pub skipped: Vec<RcloneSkippedRemote>,
    pub warnings: Vec<RcloneImportWarning>,
    pub source_path: String,
    pub total_remotes: usize,
    /// Per-profile OAuth / Jotta token blobs imported from the rclone
    /// `[remote]` sections, keyed by the freshly minted AeroFTP profile id.
    /// `#[serde(skip)]` keeps them out of the renderer-bound response: the
    /// vault writer in `lib.rs` consumes them server-side and only the
    /// `hasStoredCredential` boolean reaches the frontend. Issue #214.
    #[serde(skip)]
    pub provider_secrets: std::collections::HashMap<String, crate::profile_export::ProviderSecrets>,
}

impl RcloneImportResult {
    /// The secrets in the order of the servers, not of the map, which changes from
    /// run to run: of two remotes with different OAuth apps, the first one decides
    /// which app stays stored. Refreshable tokens come first: their refresh
    /// works only with their own app. Access-only tokens follow, then app-only
    /// remotes; equal classes keep the config's order.
    pub fn secrets_in_server_order(
        &self,
    ) -> Vec<(&String, &crate::profile_export::ProviderSecrets)> {
        let mut secrets: Vec<_> = self
            .servers
            .iter()
            .filter_map(|server| Some((&server.id, self.provider_secrets.get(&server.id)?)))
            .collect();
        secrets.sort_by_key(|(_, secret)| {
            let refreshable = secret
                .oauth
                .as_deref()
                .and_then(|token| serde_json::from_str::<serde_json::Value>(token).ok())
                .and_then(|token| {
                    token
                        .get("refresh_token")
                        .and_then(|value| value.as_str())
                        .map(|refresh| !refresh.trim().is_empty())
                })
                .unwrap_or(false);
            (!refreshable, secret.oauth.is_none())
        });
        secrets
    }
}

/// A remote that was skipped, with the reason.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RcloneSkippedRemote {
    pub name: String,
    pub rclone_type: String,
    pub reason: String,
}

/// Option keys carrying secrets in `ServerProfileExport.options`. Unified with
/// [`crate::profile_export::OPTIONS_SECRET_KEYS`] so bridge imports, CLI
/// redaction, and credential-free exports never drift apart (AWS-10).
pub const IMPORT_SECRET_OPTION_KEYS: &[&str] = crate::profile_export::OPTIONS_SECRET_KEYS;

/// `options` without the keys in [`IMPORT_SECRET_OPTION_KEYS`], for output.
pub fn options_without_secrets(options: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    let mut options = options?.clone();
    if let Some(map) = options.as_object_mut() {
        for key in IMPORT_SECRET_OPTION_KEYS {
            map.remove(*key);
        }
    }
    Some(options)
}

/// A remote that imported, but not whole: e.g. its password did not reveal,
/// so the profile carries no credential. Kept apart from `skipped`, which
/// lists remotes that did not import at all.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RcloneImportWarning {
    pub name: String,
    pub reason: String,
}

/// What one import may hold in memory once aliases and crypts are expanded.
/// Each of them is mapped from the section it opens, so its secrets are copied
/// again: 10,000 aliases over one section with a 1 MiB secret would hold about
/// 10 GiB from a 2 MiB file (Codex review RCB-02, 2026-11-06).
const MAX_RCLONE_EXPANDED_BYTES: usize = 64 * 1024 * 1024;

/// Refuse a file whose remotes would expand past [`MAX_RCLONE_EXPANDED_BYTES`].
/// A remote costs its own keys and values, and an alias or crypt also costs
/// every section on its way to the remote it opens (at most 8 hops, the bound
/// `resolve_alias_target` keeps).
fn check_rclone_expansion(
    sections: &HashMap<String, RcloneRemote>,
    source: ImportSourceKind,
) -> Result<(), String> {
    let size =
        |remote: &RcloneRemote| -> usize { remote.iter().map(|(k, v)| k.len() + v.len()).sum() };
    let mut total = 0usize;
    for remote in sections.values() {
        total = total.saturating_add(size(remote));
        let mut current = remote;
        for _ in 0..8 {
            let wraps = matches!(
                current.get("type").map(|t| t.trim()),
                Some("alias") | Some("crypt")
            );
            // `remote = base` with no colon opens the whole of `base`, as
            // `parse_crypt_remote_target` reads it, so it copies `base` too.
            let Some(base) = wraps
                .then(|| current.get("remote"))
                .flatten()
                .map(|r| r.trim())
                .map(|r| r.split_once(':').map_or(r, |(base, _)| base).trim())
            else {
                break;
            };
            let Some(next) = sections.get(base) else {
                break;
            };
            total = total.saturating_add(size(next));
            current = next;
        }
        if total > MAX_RCLONE_EXPANDED_BYTES {
            let mb = MAX_RCLONE_EXPANDED_BYTES / (1024 * 1024);
            return Err(match source {
                ImportSourceKind::RcloneFile => format!(
                    "rclone.conf expands to more than {mb} MB once its aliases and crypt remotes are \
                     resolved; split the file"
                ),
                ImportSourceKind::Template => format!(
                    "Configuration template expands to more than {mb} MB once its aliases and \
                     encrypted blocks are resolved; split the template"
                ),
            });
        }
    }
    Ok(())
}

/// The endpoint an rclone export writes for an S3 profile, in precedence order:
///   1. explicit `options.endpoint`
///   2. the profile host field (Storj S3 gateway, Cloudflare R2 via the legacy
///      URL field, generic S3 remotes embed the endpoint URL directly in the
///      host)
///   3. the provider-registry preset (Google Cloud Storage, FileLu S5, ...).
///      Without this last fallback, registry-default presets exported with no
///      endpoint at all and rclone silently fell back to the AWS auto-region
///      host `<bucket>.s3.auto.amazonaws.com`, which is unreachable (observed
///      on Google S3-interop: `dial 127.0.0.1:443`). Mirrors the connect
///      path's `apply_s3_profile_defaults`.
///
/// The Telnyx export gate (`bridge_shared::telnyx_export_credentials`) reads
/// it too, so the address it clears is the one written next to the key.
pub(crate) fn s3_export_endpoint(
    provider_id: &str,
    host: &str,
    options: Option<&serde_json::Value>,
) -> Option<String> {
    let explicit = options
        .and_then(|opts| opts.get("endpoint"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(endpoint) = explicit {
        return Some(endpoint.to_string());
    }
    let host = host.trim();
    // Amazon's host on a service preset is no endpoint, as the connection
    // reads it.
    if !host.is_empty()
        && !(host == "s3.amazonaws.com"
            && crate::connection_manifest::s3_preset_needs_endpoint(provider_id))
    {
        return Some(host.to_string());
    }
    let mut probe: HashMap<String, String> = HashMap::new();
    if let Some(opts) = options.and_then(|v| v.as_object()) {
        for (k, v) in opts {
            // A blank region is no region: it must not reach the preset
            // template, which would build an endpoint with an empty label.
            if k == "region" && v.as_str().is_some_and(|r| r.trim().is_empty()) {
                continue;
            }
            crate::profile_loader::insert_profile_option(&mut probe, k, v);
        }
    }
    // Host already tried above: resolve the preset only.
    crate::profile_loader::apply_s3_profile_defaults(&mut probe, Some(provider_id), "")
}

/// Import all supported remotes from an rclone.conf file.
/// Whether `name` is one the export generates for an alias of `base` opening
/// `path`: `<base>-path` for a start folder, `<base>-<bucket>` for a pinned
/// bucket of a bucket backend (the path is then the bucket alone), either with
/// the `-2`.. suffix
/// a taken name gets ([`RcloneNamespace::claim_generated`]). Matched on the
/// `<base>-` prefix alone, a `nas-backup` alias written by hand into the file
/// was folded into `nas`, which then opened in its folder, and disappeared.
fn is_generated_alias_name(name: &str, base: &str, base_type: &str, path: &str) -> bool {
    let start_folder = sanitize_rclone_remote_name(&format!("{base}-path"));
    let bucket = path.trim_end();
    let bucket_backend = matches!(base_type, "s3" | "swift" | "azureblob" | "b2");
    let bucket_alias = (bucket_backend && !bucket.is_empty() && !bucket.contains('/'))
        .then(|| s3_bucket_alias_name(base, bucket))
        .flatten();
    [Some(start_folder), bucket_alias]
        .into_iter()
        .flatten()
        .any(|generated| {
            name == generated
                || name
                    .strip_prefix(&format!("{generated}-"))
                    .and_then(|n| n.parse::<usize>().ok())
                    .is_some_and(|n| (2..=MAX_NAME_SUFFIX).contains(&n))
        })
}

/// Explicit user declaration for how obscured-capable secret fields
/// (`pass`, `password`, `password2`, `key_file_pass`, `api_key`, or URL userinfo)
/// in a template block are encoded. Never inferred automatically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TemplateSecretForm {
    Clear,
    Obscured,
}

impl TemplateSecretForm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clear => "clear",
            Self::Obscured => "obscured",
        }
    }
}

/// Per-block / default explicit secret form selection for template evaluation.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TemplateSecretPolicy {
    pub default_form: Option<TemplateSecretForm>,
    pub per_block: HashMap<String, TemplateSecretForm>,
}

impl TemplateSecretPolicy {
    pub fn form_for(&self, block_name: &str) -> Option<TemplateSecretForm> {
        let trimmed = block_name.trim();
        self.per_block
            .get(block_name)
            .or_else(|| self.per_block.get(trimmed))
            .copied()
            .or(self.default_form)
    }
}

/// Secret inspection metadata recorded during template evaluation for one block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateSecretBlockMeta {
    pub looks_obscured: bool,
    pub chosen_form: Option<TemplateSecretForm>,
}

/// A template block that could not be mapped into a server profile.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateSkippedBlock {
    pub name: String,
    pub backend_type: String,
    pub reason: String,
    pub start_line: usize,
}

/// A non-fatal warning generated while mapping a configuration template block.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateBlockWarning {
    pub name: String,
    pub reason: String,
    pub start_line: usize,
}

/// Evaluated output from [`evaluate_template_text`], ready for redacted preview
/// or vault commit without duplicating backend mapping rules.
#[derive(Clone)]
pub struct TemplateEngineOutput {
    pub servers: Vec<ServerProfileExport>,
    pub provider_secrets: HashMap<String, crate::profile_export::ProviderSecrets>,
    pub skipped: Vec<TemplateSkippedBlock>,
    pub warnings: Vec<TemplateBlockWarning>,
    pub parse_issues: Vec<IniParseIssue>,
    pub secret_blocks: HashMap<String, TemplateSecretBlockMeta>,
    pub crypt_secret_ancestors: HashMap<String, Vec<String>>,
    pub block_start_lines: HashMap<String, usize>,
    pub total_blocks: usize,
    pub source_label: String,
    pub capped: bool,
}

/// The workspace a native Dosya profile names, under any key a surface saves
/// it with (`bucket` from the form and the rclone import, `workspace_id` or
/// `workspace` from the CLI options and launch URLs).
fn dosya_workspace_option(options: Option<&serde_json::Value>) -> Option<String> {
    let options = options?.as_object()?;
    ["workspace_id", "workspace", "bucket"]
        .iter()
        .filter_map(|key| options.get(*key)?.as_str())
        .map(str::trim)
        .find(|w| !w.is_empty())
        .map(str::to_string)
}

/// Secret keys read through obscured password decoding for each backend type.
/// Non-obscured fields such as Cloudinary `api_key` (an account identifier)
/// must never be listed here so plaintext identifiers are neither stripped nor
/// flagged as obscured secrets.
fn obscured_secret_keys_for_type(backend_type: &str) -> &'static [&'static str] {
    match backend_type.trim().to_ascii_lowercase().as_str() {
        "ftp" | "webdav" | "mega" | "internxt" => &["pass"],
        "sftp" => &["pass", "key_file_pass"],
        "filen" => &["password", "api_key"],
        "koofr" | "opendrive" => &["password"],
        "crypt" => &["password", "password2"],
        _ => &[],
    }
}

struct MappedSectionsOutcome {
    servers: Vec<ServerProfileExport>,
    skipped: Vec<RcloneSkippedRemote>,
    warnings: Vec<RcloneImportWarning>,
    provider_secrets: HashMap<String, crate::profile_export::ProviderSecrets>,
    total_remotes: usize,
}

/// Error returned when goconfig `%(var)s` substitution exceeds depth or byte limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SubstitutionOverflow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GoconfigExpansionError {
    Intrinsic,
    Budget,
}

/// Memoized `(section_name, key) -> flag outcome` table shared across dotted
/// ancestor chains so resolving N distinct descendants visits each section at
/// most once per transport key (`O(N)` instead of `O(N^2)`).
type RcloneFlagMemo = HashMap<(String, &'static str), Result<Option<bool>, SubstitutionOverflow>>;

#[derive(Default)]
struct GoconfigDefaultMemo {
    rejected: HashSet<String>,
    values_expanded: usize,
}

#[derive(Default)]
struct RcloneTransportMemo {
    flags: RcloneFlagMemo,
    defaults: GoconfigDefaultMemo,
}

/// Resolved transport flags for one rclone section.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct EffectiveRcloneTransport {
    has_socks_proxy: bool,
    has_http_proxy: bool,
    has_external_ssh: bool,
    substitution_overflow: bool,
}

/// `Unknwon/goconfig` `_DEPTH_VALUES`: rounds of `%(name)s` substitution in one
/// `GetValue` (`conf.go:31`).
const GOCONFIG_DEPTH_VALUES: usize = 200;
/// Bounds goconfig itself lacks: it recurses through `[DEFAULT]` without limit
/// (a `[DEFAULT]` cycle overflows its stack) and grows a value without limit.
const GOCONFIG_MAX_DEFAULT_RECURSION: usize = 32;
const GOCONFIG_MAX_LOOKUPS: usize = 10_000;
const GOCONFIG_MAX_EXPANDED_BYTES: usize = 4096;

/// The leftmost match of goconfig's `varPattern`, `%\(([^\)]+)\)s`
/// (`conf.go:46`): the name runs to the first `)`, which must be followed by `s`.
///
/// Runs in strict O(n) time: if no `)` remains anywhere in the input, returns
/// `None` immediately; if a `)` is empty (`%()`) or not followed by `s`, every
/// earlier `%(` before that `)` hits the same non-matching `)`, so the scan
/// advances directly past `close`.
fn goconfig_first_reference(value: &str) -> Option<&str> {
    let mut from = 0;
    while let Some(offset) = value[from..].find("%(") {
        let start = from + offset;
        let name_start = start + 2;
        let close_rel = value[name_start..].find(')')?;
        let close = name_start + close_rel;
        if close > name_start && value[close + 1..].starts_with('s') {
            return Some(&value[start..close + 2]);
        }
        from = close + 1;
    }
    None
}

/// Expand goconfig `%(name)s` references in `raw`, the value of a key found in
/// `owning_section`, as `Unknwon/goconfig` `ConfigFile.GetValue` does
/// (`conf.go:196-221`; rclone's config file is a goconfig file):
/// - each round takes the leftmost reference and replaces every occurrence of
///   that exact text, for up to `_DEPTH_VALUES` rounds;
/// - the name looked up is the reference with the cutset `%(` trimmed from the
///   left and the cutset `)s` from the right (`strings.TrimLeft`/`TrimRight`),
///   so `%(jumps)s` looks up `jump`;
/// - the name is first a full `GetValue("DEFAULT", name)`, which expands inside
///   `[DEFAULT]` only; when `[DEFAULT]` lacks it and the owning section is not
///   `[DEFAULT]`, the owning section's raw value is used (and expanded by the
///   next rounds); otherwise the reference becomes `""`.
///
/// A reference still present after the last round (a cycle), a `[DEFAULT]`
/// recursion or lookup count past its bound, and a value past
/// `GOCONFIG_MAX_EXPANDED_BYTES` are `SubstitutionOverflow`: goconfig would
/// hand rclone literal `%(..)s` text or crash, and the caller skips the remote
/// rather than import it as a direct connection.
#[cfg(test)]
fn expand_goconfig_substitutions<'a>(
    owning_section: &'a RcloneRemote,
    default_section: Option<&'a RcloneRemote>,
    raw: &'a str,
) -> Result<std::borrow::Cow<'a, str>, SubstitutionOverflow> {
    expand_goconfig_substitutions_cached(
        owning_section,
        default_section,
        raw,
        &mut GoconfigDefaultMemo::default(),
    )
}

fn expand_goconfig_substitutions_cached<'a>(
    owning_section: &'a RcloneRemote,
    default_section: Option<&'a RcloneRemote>,
    raw: &'a str,
    default_memo: &mut GoconfigDefaultMemo,
) -> Result<std::borrow::Cow<'a, str>, SubstitutionOverflow> {
    let owning_is_default = default_section.is_some_and(|d| std::ptr::eq(d, owning_section));
    let mut lookups = 0usize;
    expand_goconfig_value(
        owning_section,
        owning_is_default,
        default_section,
        raw,
        0,
        &mut lookups,
        default_memo,
    )
    .map_err(|_| SubstitutionOverflow)
}

fn expand_goconfig_value<'a>(
    owning_section: &'a RcloneRemote,
    owning_is_default: bool,
    default_section: Option<&'a RcloneRemote>,
    raw: &'a str,
    recursion: usize,
    lookups: &mut usize,
    default_memo: &mut GoconfigDefaultMemo,
) -> Result<std::borrow::Cow<'a, str>, GoconfigExpansionError> {
    use std::borrow::Cow;
    if recursion > GOCONFIG_MAX_DEFAULT_RECURSION {
        return Err(GoconfigExpansionError::Budget);
    }
    if goconfig_first_reference(raw).is_none() {
        return Ok(Cow::Borrowed(raw));
    }
    let mut value: Cow<'a, str> = Cow::Borrowed(raw);
    for _ in 0..GOCONFIG_DEPTH_VALUES {
        let Some(reference) = goconfig_first_reference(&value).map(str::to_string) else {
            if value.len() > GOCONFIG_MAX_EXPANDED_BYTES {
                return Err(GoconfigExpansionError::Intrinsic);
            }
            return Ok(value);
        };
        *lookups += 1;
        if *lookups > GOCONFIG_MAX_LOOKUPS {
            return Err(GoconfigExpansionError::Budget);
        }
        // Match goconfig's exact key case (`conf.go:196-221`, verified live
        // against rclone v1.75.2): `[DEFAULT]` `JUMP` does not shadow `jump`.
        let name = reference
            .trim_start_matches(['%', '('])
            .trim_end_matches([')', 's']);
        let replacement: Cow<'a, str> =
            match default_section.and_then(|d| d.get(name).map(|v| (d, v))) {
                Some((default, default_raw)) => {
                    if default_memo.rejected.contains(name) {
                        return Err(GoconfigExpansionError::Intrinsic);
                    }
                    default_memo.values_expanded += 1;
                    let expanded = expand_goconfig_value(
                        default,
                        true,
                        default_section,
                        default_raw,
                        recursion + 1,
                        lookups,
                        default_memo,
                    );
                    if matches!(&expanded, Err(GoconfigExpansionError::Intrinsic)) {
                        default_memo.rejected.insert(name.to_string());
                    }
                    expanded?
                }
                None if !owning_is_default => {
                    let borrowed = owning_section.get(name).map(String::as_str).unwrap_or("");
                    Cow::Borrowed(borrowed)
                }
                None => Cow::Borrowed(""),
            };
        // Enforce `GOCONFIG_MAX_EXPANDED_BYTES` before allocating the replaced
        // string so repeated references pointing at a long value cannot OOM.
        let occurrences = value.matches(&reference).count();
        let removed = occurrences
            .checked_mul(reference.len())
            .ok_or(GoconfigExpansionError::Intrinsic)?;
        let added = occurrences
            .checked_mul(replacement.len())
            .ok_or(GoconfigExpansionError::Intrinsic)?;
        let projected_len = value
            .len()
            .checked_sub(removed)
            .and_then(|base| base.checked_add(added))
            .ok_or(GoconfigExpansionError::Intrinsic)?;
        if projected_len > GOCONFIG_MAX_EXPANDED_BYTES {
            return Err(GoconfigExpansionError::Intrinsic);
        }
        value = Cow::Owned(value.replace(&reference, &replacement));
    }
    match goconfig_first_reference(&value) {
        Some(_) => Err(GoconfigExpansionError::Intrinsic),
        None if value.len() > GOCONFIG_MAX_EXPANDED_BYTES => Err(GoconfigExpansionError::Intrinsic),
        None => Ok(value),
    }
}

/// Resolve whether `key` is non-empty for `section_name` using rclone's
/// goconfig dotted-parent lookup (`[a.b.c]` -> `[a.b]` -> `[a]`, and
/// `[.team]` -> `[DEFAULT]` when stripping the trailing suffix yields `""`).
/// Stops at the first section that explicitly defines `key` (including an empty
/// override such as `socks_proxy =`) or when the immediate non-empty dotted
/// parent section is absent, expands `%(var)s` substitutions (`[DEFAULT]`
/// first, then owning section), and memoizes every visited `(section, key)`.
fn effective_rclone_section_flag_memo(
    memo: &mut RcloneFlagMemo,
    default_memo: &mut GoconfigDefaultMemo,
    sections: &HashMap<String, RcloneRemote>,
    section_name: &str,
    key: &'static str,
    section_hops: &mut usize,
) -> Result<Option<bool>, SubstitutionOverflow> {
    let default_section = sections.get("DEFAULT");
    let mut trail: Vec<&str> = Vec::new();
    let mut current = if section_name.is_empty() {
        "DEFAULT"
    } else {
        section_name
    };
    let outcome = loop {
        if let Some(&cached) = memo.get(&(current.to_string(), key)) {
            break cached;
        }
        *section_hops += 1;
        let Some(section) = sections.get(current) else {
            let res = Ok(None);
            memo.insert((current.to_string(), key), res);
            break res;
        };
        if let Some(value) = section.get(key) {
            let res =
                expand_goconfig_substitutions_cached(section, default_section, value, default_memo)
                    .map(|expanded| Some(!expanded.trim().is_empty()));
            memo.insert((current.to_string(), key), res);
            break res;
        }
        trail.push(current);
        let Some((parent, _)) = current.rsplit_once('.') else {
            break Ok(None);
        };
        // Match goconfig (`conf.go:179-185`): stripping `.suffix` from a
        // leading-dot section like `[.team]` leaves `""`, which aliases
        // `[DEFAULT]`. Non-empty missing parents still stop lookup above.
        current = if parent.is_empty() { "DEFAULT" } else { parent };
    };
    for ancestor in trail {
        memo.insert((ancestor.to_string(), key), outcome);
    }
    outcome
}

/// Resolve and memoize the transport-warning flags (`socks_proxy`,
/// `http_proxy`, and `ssh` only when `include_ssh` is true for SFTP) for
/// `base_name`.
fn resolve_rclone_transport_cached(
    memo: &mut RcloneTransportMemo,
    sections: &HashMap<String, RcloneRemote>,
    app_section: &RcloneRemote,
    base_name: &str,
    source: ImportSourceKind,
    include_ssh: bool,
    section_hops: &mut usize,
) -> EffectiveRcloneTransport {
    let mut overflow = false;
    let mut is_active = |key: &'static str, hops: &mut usize| -> bool {
        match source {
            ImportSourceKind::RcloneFile => {
                match effective_rclone_section_flag_memo(
                    &mut memo.flags,
                    &mut memo.defaults,
                    sections,
                    base_name,
                    key,
                    hops,
                ) {
                    Ok(val) => val.unwrap_or(false),
                    Err(SubstitutionOverflow) => {
                        overflow = true;
                        false
                    }
                }
            }
            ImportSourceKind::Template => app_section
                .get(key)
                .is_some_and(|value| !value.trim().is_empty()),
        }
    };
    EffectiveRcloneTransport {
        has_socks_proxy: is_active("socks_proxy", section_hops),
        has_http_proxy: is_active("http_proxy", section_hops),
        has_external_ssh: if include_ssh {
            is_active("ssh", section_hops)
        } else {
            false
        },
        substitution_overflow: overflow,
    }
}

type RcloneUnresolvedFields = HashMap<String, HashSet<String>>;

#[derive(Default)]
struct RcloneResolution<'a> {
    raw_sections: Option<&'a HashMap<String, RcloneRemote>>,
    unresolved_inherited: Option<&'a RcloneUnresolvedFields>,
}

fn import_parsed_sections(
    mut sections: HashMap<String, RcloneRemote>,
    resolution: RcloneResolution<'_>,
    ordered_names: Option<&[String]>,
    aeroftp_export: Option<AeroftpExport>,
    config_dir: Option<&Path>,
    source: ImportSourceKind,
    url_passwords: &HashMap<String, String>,
) -> Result<MappedSectionsOutcome, String> {
    let (id_prefix, log_prefix, source_name) = match source {
        ImportSourceKind::RcloneFile => ("rclone", "[rclone import]", "rclone"),
        ImportSourceKind::Template => ("tpl", "[template import]", "configuration template"),
    };
    expand_rclone_key_files(&mut sections, config_dir)?;
    check_rclone_expansion(&sections, source)?;

    let total_remotes = sections.len();
    let mut servers = Vec::new();
    let mut skipped = Vec::new();
    let mut warnings = Vec::new();
    let mut transport_cache = RcloneTransportMemo::default();
    let mut _transport_hops = 0usize;
    let mut provider_secrets: HashMap<String, crate::profile_export::ProviderSecrets> =
        HashMap::new();

    // Legacy file imports sort section names alphabetically so the order
    // matches `rclone listremotes`. Template evaluation passes `ordered_names`
    // in block appearance order.
    let section_names: Vec<String> = match ordered_names {
        Some(names) => names
            .iter()
            .filter(|name| sections.contains_key(name.as_str()))
            .cloned()
            .collect(),
        None => {
            let mut names: Vec<String> = sections.keys().cloned().collect();
            names.sort();
            names
        }
    };

    // AeroFTP's own export carries a profile's start folder or pinned bucket
    // as an alias it names after the profile (`<name>-path`, `<name>-<bucket>`).
    // Those fold back into the profile they came from, so the round trip
    // returns one profile that opens where it did, not a profile at the root
    // plus a second one. Aliases in any other file are profiles of their own.
    let mut folded: HashSet<&str> = HashSet::new();
    let mut start_of: HashMap<&str, &str> = HashMap::new();
    if aeroftp_export.is_some() {
        for name in &section_names {
            let remote = &sections[name];
            if remote.get("type").map(|t| t.trim()) != Some("alias") {
                continue;
            }
            let Some((base, path)) = remote.get("remote").and_then(|r| r.trim().split_once(':'))
            else {
                continue;
            };
            let base = base.trim();
            let base_type = sections
                .get(base)
                .and_then(|b| b.get("type"))
                .map(|t| t.trim())
                .unwrap_or("");
            let base_is_plain = !matches!(base_type, "" | "alias" | "crypt");
            // A folder inside a Drive rooted at a folder id cannot be a path
            // (see `map_alias_remote`): folded, the start folder replaced the
            // root id and `gd:Team` opened /Team at the account root. Left as
            // an alias, the guard there skips it with the reason.
            let rooted_drive = base_type == "drive"
                && sections
                    .get(base)
                    .and_then(|b| b.get("root_folder_id"))
                    .is_some_and(|id| !id.trim().is_empty());
            let alias_has_path = !path.trim_end().trim_matches('/').is_empty();
            if base_is_plain
                && !(rooted_drive && alias_has_path)
                && is_generated_alias_name(name, base, base_type, path)
                && !start_of.contains_key(base)
            {
                start_of.insert(base, path);
                folded.insert(name.as_str());
            }
        }
    }

    for name in &section_names {
        let remote = &sections[name];
        let rclone_type = remote.get("type").map(|s| s.as_str()).unwrap_or("unknown");
        if folded.contains(name.as_str()) {
            continue;
        }
        let consumed = resolution
            .unresolved_inherited
            .map(|unresolved| failed_consumed_fields(unresolved, name, rclone_type))
            .unwrap_or_default();
        if !consumed.is_empty() {
            skipped.push(RcloneSkippedRemote {
                name: crate::bridge_shared::sanitize_warning_name(name, "rclone remote"),
                rclone_type: crate::bridge_shared::sanitize_warning_name(rclone_type, "unknown"),
                reason: format!(
                    "rclone connection field(s) {} exceeded substitution expansion limits; skipped so AeroFTP does not import a different target",
                    consumed.join(", ")
                ),
            });
            continue;
        }

        // The section holding the OAuth app (`client_id`, `client_secret`):
        // for an alias or a crypt, the remote it opens, whose token was mapped.
        let mut app_section = remote;
        let mapped = if rclone_type == "crypt" {
            map_crypt_remote(name, remote, &sections, aeroftp_export, source).map(
                |(mapped, base)| {
                    if let Some(base_remote) = sections.get(&base) {
                        app_section = base_remote;
                    }
                    (mapped, base)
                },
            )
        } else if rclone_type == "alias" {
            map_alias_remote(name, remote, &sections, aeroftp_export, source).map(
                |(mapped, base)| {
                    if let Some(base_remote) = sections.get(&base) {
                        app_section = base_remote;
                    }
                    (mapped, base)
                },
            )
        } else {
            map_remote(name, remote, aeroftp_export, source).and_then(|mut mapped| {
                if let Some(path) = start_of.get(name.as_str()) {
                    apply_rclone_start_folder(&mut mapped, path, Some(remote))?;
                }
                Ok((mapped, name.clone()))
            })
        };

        match mapped {
            Ok((mapped, base_name)) => {
                let mut dependency_failure = None;
                if matches!(rclone_type, "alias" | "crypt") {
                    let mut current = name.to_string();
                    for _ in 0..=8 {
                        let Some(dependency) = sections.get(&current) else {
                            break;
                        };
                        let dependency_type = dependency
                            .get("type")
                            .map(String::as_str)
                            .unwrap_or("unknown");
                        if let Some(unresolved) = resolution.unresolved_inherited {
                            let fields =
                                failed_consumed_fields(unresolved, &current, dependency_type);
                            if !fields.is_empty() {
                                dependency_failure = Some(fields);
                                break;
                            }
                        }
                        if !matches!(dependency_type, "alias" | "crypt") {
                            break;
                        }
                        let Some(target) = dependency.get("remote") else {
                            break;
                        };
                        let (base, _) = parse_crypt_remote_target(target);
                        if base.is_empty() || !sections.contains_key(&base) {
                            break;
                        }
                        current = base;
                    }
                }
                if let Some(fields) = dependency_failure {
                    skipped.push(RcloneSkippedRemote {
                        name: crate::bridge_shared::sanitize_warning_name(name, "rclone remote"),
                        rclone_type: crate::bridge_shared::sanitize_warning_name(
                            rclone_type,
                            "unknown",
                        ),
                        reason: format!(
                            "rclone dependency field(s) {} exceeded substitution expansion limits; skipped so AeroFTP does not import a different target",
                            fields.join(", ")
                        ),
                    });
                    continue;
                }
                if matches!(mapped.protocol.as_str(), "ftp" | "ftps" | "sftp") {
                    let include_ssh = mapped.protocol == "sftp";
                    let transport = resolve_rclone_transport_cached(
                        &mut transport_cache,
                        resolution.raw_sections.unwrap_or(&sections),
                        app_section,
                        &base_name,
                        source,
                        include_ssh,
                        &mut _transport_hops,
                    );
                    let report_name = match source {
                        ImportSourceKind::RcloneFile => {
                            crate::bridge_shared::sanitize_warning_name(name, "rclone remote")
                        }
                        // Template mode resolves `block_start_lines` by raw
                        // section name first, then sanitizes `name` on output.
                        ImportSourceKind::Template => name.clone(),
                    };
                    if transport.substitution_overflow {
                        skipped.push(RcloneSkippedRemote {
                            name: report_name,
                            rclone_type: crate::bridge_shared::sanitize_warning_name(rclone_type, "unknown"),
                            reason: format!(
                                "{source_name} transport option (`socks_proxy`, `http_proxy`, or `ssh`) exceeded substitution expansion limits; skipped so AeroFTP does not import it as a direct connection"
                            ),
                        });
                        continue;
                    }
                    // `backend/sftp/sftp.go:1277-1279`: when `ssh` is set, rclone
                    // ignores `host`, `user`, and `port` and delegates to the
                    // external command (which may target a completely different
                    // server or jump host) and bypasses its internal proxy dialer.
                    // Skip with a reason rather than saving a profile that could
                    // connect to the wrong host. Never echo or run the command.
                    if include_ssh && transport.has_external_ssh {
                        skipped.push(RcloneSkippedRemote {
                            name: report_name,
                            rclone_type: crate::bridge_shared::sanitize_warning_name(rclone_type, "unknown"),
                            reason: format!(
                                "{source_name} uses an external ssh command (`ssh`) that can target a different host or login than the profile fields; skipped so AeroFTP does not connect to the wrong server. Create the direct SFTP profile manually if needed"
                            ),
                        });
                        continue;
                    }
                    // `backend/ftp/ftp.go:465-480` and `backend/sftp/sftp.go`:
                    // when both `socks_proxy` and `http_proxy` are non-empty,
                    // rclone dials SOCKS5 only and does not fall back to HTTP CONNECT.
                    if transport.has_socks_proxy {
                        warnings.push(RcloneImportWarning {
                            name: report_name,
                            reason: format!(
                                "{source_name} uses a SOCKS5 proxy (`socks_proxy`) for this remote; the proxy is not imported and AeroFTP will connect directly"
                            ),
                        });
                    } else if transport.has_http_proxy {
                        warnings.push(RcloneImportWarning {
                            name: report_name,
                            reason: format!(
                                "{source_name} uses an HTTP CONNECT proxy (`http_proxy`) for this remote; the proxy is not imported and AeroFTP will connect directly"
                            ),
                        });
                    }
                }
                // Read here and not in `map_remote`: an alias or a crypt can name
                // the workspace in its folder, which is the start folder by now.
                let url = app_section.get("url").map(|url| url.trim());
                let no_workspace = mapped.provider_id.as_deref() == Some("dosya-webdav")
                    && url.is_some_and(|url| {
                        crate::providers::webdav::names_no_dosya_workspace(
                            url,
                            mapped.initial_path.as_deref(),
                        )
                    });
                let mapped = if no_workspace {
                    with_credential_notes(mapped, vec![DOSYA_WORKSPACE_MISSING.to_string()])
                } else {
                    mapped
                };
                if let Some(reason) = &mapped.credential_warning {
                    let clean_reason = reason.clone();
                    let safe_log_name =
                        crate::bridge_shared::sanitize_warning_name(name, "rclone remote");
                    tracing::warn!("{} block '{}': {}", log_prefix, safe_log_name, clean_reason);
                    let report_name = match source {
                        ImportSourceKind::RcloneFile => safe_log_name,
                        ImportSourceKind::Template => name.clone(),
                    };
                    warnings.push(RcloneImportWarning {
                        name: report_name,
                        reason: clean_reason,
                    });
                }
                let safe_name = crate::bridge_shared::sanitize_warning_name(name, "rclone remote");
                let id = format!(
                    "{}-{}-{}",
                    id_prefix,
                    safe_name.to_lowercase().replace(' ', "-"),
                    &crate::bridge_shared::uuid_v4()[..8]
                );

                // Issue #214: capture per-profile OAuth / Jotta blobs so the
                // vault writer can store them under the new per-profile key.
                // #128-D: also recover the BYO OAuth app client_id/secret that
                // rclone stores in plain in the remote section, so a fresh
                // device can refresh the imported token (rclone refreshes an
                // AeroFTP-minted token only with the same OAuth app).
                // An app with no token yet still belongs to the vault: a later sign-in
                // on this device needs it.
                let pick = |k: &str| {
                    app_section
                        .get(k)
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                };
                let (oauth_client_id, oauth_client_secret) = if mapped.oauth_token.is_some()
                    || crate::bridge_commands::rclone_oauth_client_cred_key(&mapped.protocol)
                        .is_some()
                {
                    (pick("client_id"), pick("client_secret"))
                } else {
                    (None, None)
                };
                if mapped.oauth_token.is_some()
                    || mapped.jotta_refresh.is_some()
                    || mapped.proton_session.is_some()
                    || oauth_client_id.is_some()
                    || oauth_client_secret.is_some()
                {
                    provider_secrets.insert(
                        id.clone(),
                        crate::profile_export::ProviderSecrets {
                            oauth: mapped.oauth_token,
                            jotta_refresh: mapped.jotta_refresh,
                            proton_native_session: mapped.proton_session,
                            oauth_client_id,
                            oauth_client_secret,
                            ..Default::default()
                        },
                    );
                }

                servers.push(ServerProfileExport {
                    id,
                    name: match source {
                        ImportSourceKind::RcloneFile => safe_name,
                        ImportSourceKind::Template => name.clone(),
                    },
                    host: mapped.host,
                    port: mapped.port,
                    username: mapped.username,
                    protocol: Some(mapped.protocol),
                    initial_path: mapped.initial_path,
                    local_initial_path: None,
                    color: None,
                    last_connected: None,
                    options: mapped.options,
                    provider_id: mapped.provider_id,
                    credential: mapped
                        .password
                        .or_else(|| url_passwords.get(&base_name).cloned()),
                    has_stored_credential: None,
                    public_url_base: None,
                    ..Default::default()
                });
            }
            Err(reason) => {
                let report_name = match source {
                    ImportSourceKind::RcloneFile => {
                        crate::bridge_shared::sanitize_warning_name(name, "rclone remote")
                    }
                    ImportSourceKind::Template => name.clone(),
                };
                skipped.push(RcloneSkippedRemote {
                    name: report_name,
                    rclone_type: crate::bridge_shared::sanitize_warning_name(
                        rclone_type,
                        "unknown",
                    ),
                    reason,
                });
            }
        }
    }

    Ok(MappedSectionsOutcome {
        servers,
        skipped,
        warnings,
        provider_secrets,
        total_remotes,
    })
}

/// Split one `Unknwon/goconfig` (`read.go`) key/value assignment on its first
/// unquoted `=` or `:`, unquoting keys wrapped in `"""..."""`, `"..."`, or
/// `` `...` `` and values wrapped in `"""..."""` or `` `...` `` (matching live
/// `rclone v1.75.2 config dump`) while preserving exact key case.
fn split_goconfig_assignment(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let (key, delim) = if let Some(after_open) = trimmed.strip_prefix("\"\"\"") {
        let close_rel = after_open.find("\"\"\"")?;
        let key = &after_open[..close_rel];
        let after_close = &after_open[close_rel + 3..];
        let rel = after_close.find(['=', ':'])?;
        (key, 3 + close_rel + 3 + rel)
    } else if matches!(bytes[0], b'"' | b'`') {
        let quote = bytes[0];
        let close = trimmed[1..].find(char::from(quote))? + 1;
        let key = &trimmed[1..close];
        let rest = &trimmed[close + 1..];
        let rel = rest.find(['=', ':'])?;
        (key, close + 1 + rel)
    } else {
        let delim = trimmed.find(['=', ':'])?;
        (trimmed[..delim].trim(), delim)
    };
    if key.is_empty() {
        return None;
    }
    let raw_val = trimmed[delim + 1..].trim();
    let value =
        if raw_val.len() >= 6 && raw_val.starts_with("\"\"\"") && raw_val.ends_with("\"\"\"") {
            &raw_val[3..raw_val.len() - 3]
        } else if let Some(quoted) = raw_val.strip_prefix('`') {
            quoted.rfind('`').map_or(raw_val, |close| &quoted[..close])
        } else {
            raw_val
        };
    Some((key.to_string(), value.to_string()))
}

/// Parse `rclone.conf` using `Unknwon/goconfig` `read.go` grammar for transport
/// and substitution resolution: leading assignments before the first `[section]`
/// header populate `[DEFAULT]`, both `=` and `:` delimiters are accepted, quoted
/// keys (`"ssh"` / `` `ssh` ``) are unquoted, exact key case is preserved, and
/// `-` assignments become `#N` with numbering reset at each section header.
fn parse_rclone_goconfig_raw_sections(content: &str) -> HashMap<String, RcloneRemote> {
    let mut sections: HashMap<String, RcloneRemote> = HashMap::new();
    let mut current_section = "DEFAULT".to_string();
    let mut section_count = 0usize;
    let mut auto_key_count = 1usize;

    for (idx, raw_line) in content.lines().enumerate() {
        let stripped = if idx == 0 {
            raw_line.strip_prefix('\u{FEFF}').unwrap_or(raw_line)
        } else {
            raw_line
        };
        let line = stripped.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let name = inner.trim();
            if name.is_empty() {
                continue;
            }
            if !sections.contains_key(name) {
                if section_count >= MAX_REMOTES {
                    break;
                }
                section_count += 1;
                sections.insert(name.to_string(), HashMap::new());
            }
            current_section = name.to_string();
            auto_key_count = 1;
            continue;
        }
        if line.starts_with('[') {
            continue;
        }
        if let Some((key, value)) = split_goconfig_assignment(line) {
            let key = if key == "-" {
                let numbered = format!("#{auto_key_count}");
                auto_key_count += 1;
                numbered
            } else {
                key
            };
            sections
                .entry(current_section.clone())
                .or_default()
                .insert(key, value);
        }
    }

    sections
}

fn materialize_rclone_inherited_fields(
    sections: &HashMap<String, RcloneRemote>,
    measured_peak: &mut usize,
) -> Result<(HashMap<String, RcloneRemote>, RcloneUnresolvedFields), String> {
    let mut effective = sections.clone();
    let mut unresolved = RcloneUnresolvedFields::new();
    let mut default_memo = GoconfigDefaultMemo::default();
    let mut total = sections
        .values()
        .map(|remote| remote.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>())
        .sum::<usize>();
    *measured_peak = total;
    let mut charge = |total: &mut usize, bytes: usize| -> Result<(), String> {
        *total = total.saturating_add(bytes);
        *measured_peak = (*measured_peak).max(*total);
        if *total > MAX_RCLONE_EXPANDED_BYTES {
            let mb = MAX_RCLONE_EXPANDED_BYTES / (1024 * 1024);
            return Err(format!(
                "rclone.conf expands to more than {mb} MB once its aliases and crypt remotes are resolved; split the file"
            ));
        }
        Ok(())
    };

    for name in sections.keys() {
        let own = &sections[name];
        for (key, raw) in own {
            match expand_goconfig_substitutions_cached(
                own,
                sections.get("DEFAULT"),
                raw,
                &mut default_memo,
            ) {
                Ok(value) => {
                    let old_size = key.len() + raw.len();
                    total = total.saturating_sub(old_size);
                    charge(&mut total, key.len() + value.len())?;
                    effective
                        .get_mut(name)
                        .expect("section cloned")
                        .insert(key.clone(), value.into_owned());
                }
                Err(_) => {
                    unresolved
                        .entry(name.clone())
                        .or_default()
                        .insert(key.clone());
                }
            }
        }

        let mut current = name.as_str();
        let mut ancestor_work = 0usize;
        while let Some((parent, _)) = current.rsplit_once('.') {
            let parent = if parent.is_empty() { "DEFAULT" } else { parent };
            let Some(section) = sections.get(parent) else {
                break;
            };
            for (key, raw) in section {
                ancestor_work += 1;
                if ancestor_work > GOCONFIG_MAX_LOOKUPS {
                    return Err(
                        "rclone.conf exceeds the ancestor-resolution work limit; split the dotted section chain"
                            .to_string(),
                    );
                }
                if effective[name].contains_key(key) {
                    continue;
                }
                match expand_goconfig_substitutions_cached(
                    section,
                    sections.get("DEFAULT"),
                    raw,
                    &mut default_memo,
                ) {
                    Ok(value) => {
                        charge(&mut total, key.len() + value.len())?;
                        effective
                            .get_mut(name)
                            .expect("section cloned")
                            .insert(key.clone(), value.into_owned());
                    }
                    Err(_) => {
                        unresolved
                            .entry(name.clone())
                            .or_default()
                            .insert(key.clone());
                    }
                }
            }
            current = parent;
        }
    }
    Ok((effective, unresolved))
}

/// Path-style S3 presets whose region rclone must be told, because its blind
/// `us-east-1` is not one they sign with: the endpoint's label when the
/// preset's template names one, else the preset's default.
fn signs_with_preset_region(provider_id: &str) -> bool {
    matches!(
        provider_id,
        "dosya-s3"
            | "strg"
            | "telnyx"
            | "edge-storage"
            | "altare-u3"
            | "scaleway"
            | "linode-object-storage"
    )
}

pub fn import_rclone(config_path: &Path) -> Result<RcloneImportResult, String> {
    // Read through the cap, not after a size check: a file that grows between
    // the caller's metadata check and this read cannot get past it.
    let content = {
        use std::io::Read;
        let cap = crate::bridge_shared::MAX_IMPORT_FILE_BYTES;
        let mut bytes = Vec::new();
        crate::bridge_shared::open_regular_file(config_path)
            .and_then(|f| f.take(cap + 1).read_to_end(&mut bytes))
            .map_err(|e| format!("Read rclone.conf: {}", e))?;
        if bytes.len() as u64 > cap {
            return Err(format!(
                "rclone.conf is larger than {} MB",
                cap / (1024 * 1024)
            ));
        }
        String::from_utf8(bytes).map_err(|e| format!("Read rclone.conf: {}", e))?
    };

    let parsed_ini = parse_ini_sections_with_spans(&content);
    if parsed_ini.capped {
        log::warn!("rclone import: stopped at the {MAX_REMOTES}-remote cap");
    }
    let mut sections: HashMap<String, RcloneRemote> = parsed_ini
        .sections
        .into_iter()
        .map(|section| (section.name, section.data))
        .collect();
    let raw_sections = parse_rclone_goconfig_raw_sections(&content);
    let mut measured_peak = 0;
    let (effective_sections, unresolved_inherited) =
        materialize_rclone_inherited_fields(&raw_sections, &mut measured_peak)?;
    for (name, data) in &mut sections {
        if let Some(raw) = effective_sections.get(name) {
            data.clone_from(raw);
        }
    }
    let aeroftp_export = aeroftp_export_header(&content);
    let outcome = import_parsed_sections(
        sections,
        RcloneResolution {
            raw_sections: Some(&raw_sections),
            unresolved_inherited: Some(&unresolved_inherited),
        },
        None,
        aeroftp_export,
        rclone_config_dir(config_path).as_deref(),
        ImportSourceKind::RcloneFile,
        &HashMap::new(),
    )?;

    Ok(RcloneImportResult {
        servers: outcome.servers,
        skipped: outcome.skipped,
        warnings: outcome.warnings,
        source_path: config_path.display().to_string(),
        total_remotes: outcome.total_remotes,
        provider_secrets: outcome.provider_secrets,
    })
}

/// Evaluate raw INI configuration template text into AeroFTP profile drafts,
/// line-numbered syntax diagnostics, and explicit-choice secret metadata without
/// guessing or touching disk / vault.
pub(crate) fn evaluate_template_text(
    content: &str,
    base_dir: Option<&Path>,
    source_label: &str,
    secret_policy: &TemplateSecretPolicy,
) -> Result<TemplateEngineOutput, String> {
    let cap = crate::bridge_shared::MAX_IMPORT_FILE_BYTES as usize;
    if content.len() > cap {
        return Err(format!(
            "Configuration template exceeds the {} MB limit.",
            cap / (1024 * 1024)
        ));
    }

    let trimmed_bom = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let parsed = parse_ini_sections_with_spans(trimmed_bom);
    let mut ordered_names: Vec<String> = Vec::with_capacity(parsed.sections.len());
    let mut block_start_lines: HashMap<String, usize> =
        HashMap::with_capacity(parsed.sections.len());
    let mut sections: HashMap<String, RcloneRemote> = HashMap::with_capacity(parsed.sections.len());
    let mut own_secret_blocks: HashMap<String, TemplateSecretBlockMeta> = HashMap::new();
    let mut raw_section_secrets: HashMap<String, Vec<(&'static str, String)>> = HashMap::new();
    let mut secret_blocks: HashMap<String, TemplateSecretBlockMeta> = HashMap::new();
    let mut url_passwords: HashMap<String, String> = HashMap::new();

    for section in parsed.sections {
        ordered_names.push(section.name.clone());
        block_start_lines.insert(section.name.clone(), section.start_line);

        let mut data = section.data;

        // Strip userinfo from URL fields before preview or backend mapping
        // sees them so credentials never reach host or preview payloads.
        // URL-embedded passwords are already clear text by RFC 3986 and stay out
        // of `data["pass"]` so explicit `pass` always wins and URL passwords are
        // stored verbatim without prompting for a secret-form choice.
        if let Some(raw_url) = data.get("url").cloned() {
            let parts = parse_webdav_url_parts(&raw_url);
            if parts.userinfo_user.is_some() || parts.userinfo_pass.is_some() {
                data.insert("url".to_string(), parts.sanitized_url);
                if data
                    .get("user")
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    if let Some(u) = parts.userinfo_user {
                        data.insert("user".to_string(), u);
                    }
                }
                if data
                    .get("pass")
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    if let Some(p) = parts.userinfo_pass {
                        url_passwords.insert(section.name.clone(), p);
                    }
                }
            }
        }

        // Collect present obscured-capable secret fields for this backend type
        // and never guess plain vs obscured; defer encoding/stripping until
        // wrapper (`alias`/`crypt`) chains are inspected so an alias answer can
        // satisfy a skipped/deselected base block.
        let block_type = data.get("type").map(String::as_str).unwrap_or("");
        let obscured_keys = obscured_secret_keys_for_type(block_type);
        let mut present_secrets: Vec<(&'static str, String)> = Vec::new();
        for &key in obscured_keys {
            if let Some(raw_val) = data.get(key) {
                if !raw_val.is_empty() {
                    present_secrets.push((key, raw_val.clone()));
                }
            }
        }

        if !present_secrets.is_empty() {
            let looks_obscured = present_secrets
                .iter()
                .all(|(_, v)| matches!(reveal_canonical_rclone(v), Ok(ref dec) if !dec.is_empty()));
            let chosen_form = secret_policy.form_for(&section.name);
            own_secret_blocks.insert(
                section.name.clone(),
                TemplateSecretBlockMeta {
                    looks_obscured,
                    chosen_form,
                },
            );
            for &key in obscured_keys {
                data.remove(key);
            }
            raw_section_secrets.insert(section.name.clone(), present_secrets);
        }

        sections.insert(section.name, data);
    }

    // Collect wrapper chains and allow an `alias` answer to satisfy an unchosen
    // inherited base block when the base itself has no direct policy choice (e.g.
    // because the base is skipped). `crypt` wrappers do not infer a skipped
    // base's form because `crypt` carries its own separate password.
    let wrapper_ancestors =
        |sections: &HashMap<String, RcloneRemote>, start_name: &str| -> Vec<String> {
            let mut chain = Vec::new();
            let Some(mut cur) = sections.get(start_name) else {
                return chain;
            };
            let mut visited: HashSet<&str> = HashSet::new();
            visited.insert(start_name);
            for _ in 0..8 {
                let cur_type = cur
                    .get("type")
                    .map(|t| t.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                if !matches!(cur_type.as_str(), "alias" | "crypt") {
                    break;
                }
                let Some(target) = cur.get("remote").map(|r| r.trim()) else {
                    break;
                };
                let next_name = target.split_once(':').map_or(target, |(b, _)| b).trim();
                if next_name.is_empty() || !visited.insert(next_name) {
                    break;
                }
                chain.push(next_name.to_string());
                let Some(next) = sections.get(next_name) else {
                    break;
                };
                cur = next;
            }
            chain
        };

    let mut alias_derived_forms: HashMap<String, TemplateSecretForm> = HashMap::new();
    for name in &ordered_names {
        let Some(remote) = sections.get(name) else {
            continue;
        };
        let rtype = remote
            .get("type")
            .map(|t| t.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if rtype != "alias" {
            continue;
        }
        let Some(wrapper_form) = secret_policy.form_for(name) else {
            continue;
        };
        for ancestor in wrapper_ancestors(&sections, name) {
            if own_secret_blocks
                .get(&ancestor)
                .is_some_and(|m| m.chosen_form.is_none())
            {
                if let Some(&prev) = alias_derived_forms.get(&ancestor) {
                    if prev != wrapper_form {
                        return Err(format!(
                            "Conflicting secret forms selected across wrappers for block '{ancestor}'."
                        ));
                    }
                } else {
                    alias_derived_forms.insert(ancestor, wrapper_form);
                }
            }
        }
    }

    for (name, present_secrets) in raw_section_secrets {
        let effective_form = own_secret_blocks
            .get(&name)
            .and_then(|m| m.chosen_form)
            .or_else(|| alias_derived_forms.get(&name).copied());
        if let Some(form) = effective_form {
            if let Some(data) = sections.get_mut(&name) {
                match form {
                    TemplateSecretForm::Clear => {
                        for (key, raw_val) in present_secrets {
                            let obscured = obscure_password(&raw_val)?;
                            data.insert(key.to_string(), obscured);
                        }
                    }
                    TemplateSecretForm::Obscured => {
                        for (key, raw_val) in present_secrets {
                            data.insert(key.to_string(), raw_val);
                        }
                    }
                }
            }
        }
    }

    // Propagate wrapped base (and intermediate wrapper) secret-form metadata
    // onto `alias` and `crypt` blocks so preview and apply enforce secret-form
    // choices uniformly along wrapper chains, and record each `crypt` block's
    // secret-carrying ancestors for preview inheritance reporting.
    let mut crypt_secret_ancestors: HashMap<String, Vec<String>> = HashMap::new();
    for (name, remote) in &sections {
        let mut chain_metas: Vec<TemplateSecretBlockMeta> = Vec::new();
        if let Some(own) = own_secret_blocks.get(name) {
            chain_metas.push(own.clone());
        }
        let rtype = remote
            .get("type")
            .map(|t| t.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let wrapper_form = secret_policy.form_for(name);
        if matches!(rtype.as_str(), "alias" | "crypt") {
            let mut crypt_inherited = Vec::new();
            for ancestor in wrapper_ancestors(&sections, name) {
                if let Some(meta) = own_secret_blocks.get(&ancestor) {
                    chain_metas.push(meta.clone());
                    if rtype == "crypt" {
                        crypt_inherited.push(ancestor);
                    }
                }
            }
            if rtype == "crypt" && !crypt_inherited.is_empty() {
                crypt_secret_ancestors.insert(name.clone(), crypt_inherited);
            }
        }
        if !chain_metas.is_empty() {
            let looks_obscured = chain_metas.iter().all(|m| m.looks_obscured);
            let chosen_form = if rtype == "alias" && !own_secret_blocks.contains_key(name) {
                if chain_metas.iter().all(|m| m.chosen_form.is_some()) {
                    chain_metas[0].chosen_form
                } else {
                    wrapper_form
                }
            } else if chain_metas.iter().any(|m| m.chosen_form.is_none()) {
                None
            } else {
                chain_metas[0].chosen_form
            };
            secret_blocks.insert(
                name.clone(),
                TemplateSecretBlockMeta {
                    looks_obscured,
                    chosen_form,
                },
            );
        }
    }

    let aeroftp_export = aeroftp_export_header(trimmed_bom);
    let outcome = import_parsed_sections(
        sections,
        RcloneResolution::default(),
        Some(&ordered_names),
        aeroftp_export,
        base_dir,
        ImportSourceKind::Template,
        &url_passwords,
    )?;

    let skipped = outcome
        .skipped
        .into_iter()
        .map(|s| TemplateSkippedBlock {
            start_line: block_start_lines.get(&s.name).copied().unwrap_or(1),
            name: crate::bridge_shared::sanitize_warning_name(&s.name, "rclone remote"),
            backend_type: s.rclone_type,
            reason: s.reason,
        })
        .collect();

    let warnings = outcome
        .warnings
        .into_iter()
        .map(|w| TemplateBlockWarning {
            start_line: block_start_lines.get(&w.name).copied().unwrap_or(1),
            name: crate::bridge_shared::sanitize_warning_name(&w.name, "rclone remote"),
            reason: w.reason,
        })
        .collect();

    Ok(TemplateEngineOutput {
        servers: outcome.servers,
        provider_secrets: outcome.provider_secrets,
        skipped,
        warnings,
        parse_issues: parsed.issues,
        secret_blocks,
        crypt_secret_ancestors,
        block_start_lines,
        total_blocks: outcome.total_remotes,
        source_label: source_label.to_string(),
        capped: parsed.capped,
    })
}

// uuid_v4 now lives in `crate::bridge_shared` (Refactor 6).

// ============ Export to rclone.conf ============

/// A server profile to export as rclone remote.
#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RcloneExportServer {
    /// The profile's id: the key of its secret in the passwords map
    /// ([`crate::bridge_shared::export_secret`]).
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub host: String,
    pub port: u32,
    pub username: String,
    pub protocol: Option<String>,
    pub options: Option<serde_json::Value>,
    pub provider_id: Option<String>,
    // Password is fetched from vault separately and passed in
}

/// One shell argument for an rclone command written into the exported file:
/// `"My Internxt:"` for commands that take a remote, `"My Internxt"` for
/// `rclone config update`, which takes the bare name. Names come out of
/// `sanitize_rclone_remote_name`, which keeps only ASCII `[A-Za-z0-9_.+@ -]`,
/// so a space is the only character that needs protecting and nothing in a
/// name can close or expand a double-quoted string.
fn rclone_shell_arg(remote_name: &str, with_colon: bool) -> String {
    format!("\"{}{}\"", remote_name, if with_colon { ":" } else { "" })
}

/// Sanitize a saved-profile name into a valid rclone remote name.
///
/// rclone validates remote names against `^[\w.+@ -]+$` and additionally
/// rejects a leading `-`/space and a trailing space
/// (`fspath.CheckConfigName`, `\w` being ASCII-only in Go's regexp).
/// AeroFTP profile names are free-form and routinely contain characters
/// rclone refuses, e.g. `axpbuntu-remote (admin)` (parentheses). The
/// previous export only stripped INI-breaking characters (`[ ] CR LF`),
/// so such profiles produced a config rclone could not even load. This
/// maps every disallowed character to `-`, collapses runs of separators
/// to a single `-`, and trims the edges. Names that already worked
/// (single internal spaces, e.g. `axpbuntu lab MinIO`) are left intact.
/// Returns an empty string only if nothing usable remains; the caller
/// skips those.
fn sanitize_rclone_remote_name(name: &str) -> String {
    let mapped = name.chars().map(|c| {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '@' | ' ' | '-') {
            c
        } else {
            '-'
        }
    });

    // Collapse runs of 2+ separators ([space-]) into a single '-' so a
    // replaced bracket adjacent to an existing space/dash does not leave
    // "remote -admin-". A lone space is a run of length 1 and survives.
    let mut collapsed = String::with_capacity(name.len());
    let mut sep_run = 0usize;
    for c in mapped {
        if c == ' ' || c == '-' {
            sep_run += 1;
            match sep_run {
                1 => collapsed.push(c),
                2 => {
                    collapsed.pop();
                    collapsed.push('-');
                }
                _ => {}
            }
        } else {
            sep_run = 0;
            collapsed.push(c);
        }
    }

    collapsed.trim_matches(|c| c == ' ' || c == '-').to_string()
}

/// Export server profiles to rclone.conf INI format.
/// Passwords are obscured using rclone's AES-256-CTR scheme for compatibility.
/// Strip CR/LF from a value bound for an rclone INI `key = value` line.
///
/// rclone's INI does not support multi-line values for these keys, so a profile
/// field containing a newline could otherwise inject a second `[section]` into
/// the generated `rclone.conf` (e.g. a host of `h\n[evil]\ntype = local`).
/// Stripping is loss-free for any value rclone could actually load and closes
/// the injection vector for the bridge import -> re-export round-trip.
fn ini_value(s: &str) -> String {
    s.replace(['\r', '\n'], "")
}

/// Return a copy of `server` with every free-text field (host, username, and
/// each string value in `options`) stripped of CR/LF, so the rest of the export
/// can write them verbatim without risk of `[section]` forgery. The remote name
/// is handled separately by `sanitize_rclone_remote_name`; secrets pulled from
/// the password map are wrapped with `ini_value` at their write sites.
fn sanitize_export_server(server: &RcloneExportServer) -> RcloneExportServer {
    let mut out = server.clone();
    out.host = ini_value(&server.host);
    out.username = ini_value(&server.username);
    if let Some(serde_json::Value::Object(map)) = out.options.as_mut() {
        for (key, value) in map.iter_mut() {
            if OBSCURED_EXPORT_OPTION_KEYS.contains(&key.as_str()) {
                continue;
            }
            if let serde_json::Value::String(s) = value {
                *s = ini_value(s);
            }
        }
    }
    out
}

/// Where the alias a crypt overlay wraps opens inside the clear remote: a
/// start folder (a path of the app's, like the overlay scope) or a pinned
/// bucket (which the app's paths are already inside).
#[derive(Clone, Copy, Debug)]
enum AliasRoot<'a> {
    Folder(&'a str),
    Bucket(&'a str),
}

impl<'a> AliasRoot<'a> {
    fn path(self) -> &'a str {
        match self {
            AliasRoot::Folder(path) | AliasRoot::Bucket(path) => path,
        }
    }
}

/// Options written only through `obscure_password`, whose output has no line
/// break: their bytes are the key material (a crypt password and salt derive
/// the encryption key, a passphrase unlocks the key file), so stripping a
/// CR/LF from them would export a different secret, not a safer line.
const OBSCURED_EXPORT_OPTION_KEYS: &[&str] = &[
    "rcloneCryptPassword",
    "rcloneCryptPassword2",
    "key_passphrase",
];

/// Derive rclone's `remote = <base>:<path>` for a crypt overlay.
///
/// Prefers an already-imported `rcloneCryptRemote` (`name:path` or a bare
/// path) and rewrites the name half to this export's sanitized base, so a
/// rename of the parent remote cannot leave the crypt remote pointing at a
/// section that no longer exists. Falls back to the pinned overlay scope
/// (`rcloneCryptOverlayScope` / a leading-slash path). Empty scope means
/// the whole remote: `base:`.
///
/// The imported path is from the root of the clear remote (`clear_name`),
/// while an alias base (the start folder, a pinned bucket) already points at
/// `base_root` inside it: the path is taken relative to that folder, or, when
/// it lies outside it, the crypt wraps the clear remote. Written as it was,
/// `vault:/enc` exported over the alias `vault-path = vault:/enc` became
/// `vault-path:/enc`, which is `vault:/enc/enc`. The overlay scope is already
/// relative to the start folder; when that folder has no alias in the file
/// (`folder`: its name ends in a space, or no name was free), the crypt wraps
/// the clear remote at that folder, written as its alias would hold it.
fn crypt_export_remote_target(
    base_name: &str,
    clear_name: &str,
    base_root: Option<AliasRoot<'_>>,
    folder: Option<&str>,
    options: &serde_json::Value,
) -> String {
    // A space at the start is part of a folder name (`nas: docs` opens
    // ` docs`), as in `apply_rclone_start_folder`; trimmed, the alias of
    // `~/ docs` became `docs` and no longer held a scope inside it.
    // Nor is a space at the end trimmed: a filled `{username}` can end the
    // folder in one, and trimmed it named another folder; the refusal of an
    // edge space (`crypt_section`) has to see it.
    let trim = |p: &str| p.trim_start_matches('/').trim_end_matches('/').to_string();
    let target = |name: &str, path: &str| {
        if path.is_empty() {
            format!("{name}:")
        } else {
            format!("{name}:/{path}")
        }
    };
    let from_imported = options
        .get("rcloneCryptRemote")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(existing) = from_imported {
        let path = trim(&if existing.contains(':') {
            parse_crypt_remote_target(existing).1.unwrap_or_default()
        } else {
            existing.to_string()
        });
        return match base_root
            .map(|root| trim(root.path()))
            .filter(|root| !root.is_empty())
        {
            None => target(base_name, &path),
            Some(root) if path == root => target(base_name, ""),
            Some(root) => match path.strip_prefix(&format!("{root}/")) {
                Some(rest) => target(base_name, rest),
                None => target(clear_name, &path),
            },
        };
    }
    let scope = trim(
        options
            .get("rcloneCryptOverlayScope")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    // The app persists the scope as an absolute path at or under the start
    // folder (`resolveOverlayScope` in `src/utils/overlayScope.ts`), so over
    // an alias it is taken relative to that folder, like the imported path
    // above. Written as it was, the scope equal to the start folder
    // `/home/u/vault` became `nas-path:/home/u/vault`, which is the folder
    // inside itself (measured on 2026-11-06: three rclone-crypt SFTP profiles,
    // "directory not found"). A scope outside the folder is an older relative
    // one (`/vault` under `/team`) and keeps its meaning. A pinned bucket is
    // not in the scope at all: the app's paths start inside it, so `/media/vault`
    // under the bucket `media` is the key prefix `media/vault`, and stripped
    // like a folder it became `vault`, where no encrypted file is.
    let folder_root = match base_root {
        Some(AliasRoot::Folder(root)) => Some(root),
        Some(AliasRoot::Bucket(_)) | None => None,
    };
    let scope = match folder_root.map(trim).filter(|root| !root.is_empty()) {
        Some(root) if scope == root => String::new(),
        Some(root) => scope
            .strip_prefix(&format!("{root}/"))
            .map(str::to_string)
            .unwrap_or(scope),
        None => scope,
    };
    match folder.map(|folder| folder.trim_end_matches('/')) {
        Some(folder) => {
            let folder_rel = trim(folder);
            let scope = if scope == folder_rel {
                String::new()
            } else {
                scope
                    .strip_prefix(&format!("{folder_rel}/"))
                    .map(str::to_string)
                    .unwrap_or(scope)
            };
            if scope.is_empty() {
                format!("{clear_name}:{folder}")
            } else if folder.is_empty() {
                // The login folder an sftp remote opens: `nas:vault` is under
                // it, `nas:/vault` at the server root.
                format!("{clear_name}:{scope}")
            } else {
                format!("{clear_name}:{folder}/{scope}")
            }
        }
        None => target(base_name, &scope),
    }
}

/// The drive ID and static API token an exported kDrive remote is written
/// from, validated before the profile's section name is claimed.
struct KdriveExportCredentials<'a> {
    drive_id: String,
    token: &'a str,
}

/// Validate a kDrive profile for export from the profile as stored, before
/// [`sanitize_export_server`] strips anything from it. The drive ID is read
/// through `apply_profile_options`, the normalization the connect paths
/// run: the GUI form writes it as `bucket` and newer profiles as
/// `drive_id`; a numeric `bucket` counts only when `drive_id` is absent,
/// and two spellings that disagree are refused rather than picking the
/// drive a GUI or a CLI profile would reach. The token must already be the
/// static Bearer token AeroFTP sends; it is never cleaned into another.
fn kdrive_export_credentials<'a>(
    server: &RcloneExportServer,
    password: Option<&'a str>,
) -> Result<KdriveExportCredentials<'a>, String> {
    let profile = serde_json::json!({
        "protocol": server.protocol,
        "providerId": server.provider_id,
        "options": server.options,
    });
    let mut extra: HashMap<String, String> = HashMap::new();
    crate::profile_loader::apply_profile_options(&mut extra, &profile);
    let field = |key: &str| {
        extra
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    };
    let (drive_id, bucket) = (field("drive_id"), field("bucket"));
    if let (Some(drive), Some(bucket)) = (drive_id, bucket) {
        if drive != bucket {
            return Err(
                "kdrive profile's drive_id and bucket name different drives; align them before \
                 export"
                    .to_string(),
            );
        }
    }
    let drive_id = drive_id
        .or(bucket)
        .filter(|drive_id| kdrive_is_ascii_decimal(drive_id))
        .ok_or_else(|| {
            "kdrive profile has no numeric drive_id in its options, which rclone's kdrive \
             backend needs as `drive_id`"
                .to_string()
        })?;
    let token = password
        .filter(|token| kdrive_is_static_bearer_token(token))
        .ok_or_else(|| {
            "kdrive profile has no usable static API token: use an API token from Infomaniak \
             Manager (Developer > API Tokens)"
                .to_string()
        })?;
    Ok(KdriveExportCredentials {
        drive_id: drive_id.to_string(),
        token,
    })
}

/// Cloudinary's account name. The app's form keeps it in `options.bucket`;
/// a profile keyed by hand may carry it as the host instead, which is how
/// the provider reads it too (`provider_commands.rs` and the CLI's profile
/// loader).
fn cloudinary_cloud_name(server: &RcloneExportServer) -> Option<String> {
    server
        .options
        .as_ref()
        .and_then(|o| o.get("bucket"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let host = server.host.trim();
            (!host.is_empty() && host != "api.cloudinary.com").then(|| host.to_string())
        })
}

/// The ImageKit public key, which AeroFTP itself never needs (it signs with
/// the private key) and so only holds for a profile imported from an rclone
/// remote.
fn imagekit_public_key(options: Option<&serde_json::Value>) -> Option<&str> {
    options
        .and_then(|o| o.get("imagekit_public_key"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// rclone's `endpoint` is the whole URL endpoint. The app's "URL Endpoint ID"
/// field holds either the bare id or the URL pasted from the dashboard, and a
/// bare id lives under `ik.imagekit.io`.
fn imagekit_rclone_endpoint(id: &str) -> String {
    let id = id.trim().trim_end_matches('/');
    if http_scheme_of(id).is_some() {
        with_http_scheme(id)
    } else {
        format!("https://ik.imagekit.io/{}", id.trim_start_matches('/'))
    }
}

/// Why a Cloudinary or ImageKit profile cannot become a working rclone
/// remote, when a field rclone needs is not on the profile. Checked before a
/// section name is claimed, like Zoho's region and root folder.
fn rclone_required_field_missing(proto: &str, server: &RcloneExportServer) -> Option<String> {
    match proto {
        // Without `cloud_name` rclone v1.75.1 still creates the remote, and
        // every listing then fails on the HTML page Cloudinary answers with.
        "cloudinary" if cloudinary_cloud_name(server).is_none() => Some(
            "the profile has no Cloudinary cloud name, which rclone's cloudinary \
             backend needs as `cloud_name`"
                .to_string(),
        ),
        // rclone v1.75.1 refuses the remote outright: "ImageKit.io public key
        // is required".
        "proton" if proton_mode_of(server) != "native" => Some(
            "AeroFTP reaches this profile through Proton's own CLI, which keeps the \
             session in its keyring, so the vault holds nothing rclone's protondrive \
             backend can use. Create the remote with `rclone config`."
                .to_string(),
        ),
        "proton" if proton_session_of(server).is_none() => Some(
            concat!(
                "the profile is not signed in to Proton: ",
                crate::providers::proton_sign_in_hint!(),
                ", then export again"
            )
            .to_string(),
        ),
        "imagekit" if imagekit_public_key(server.options.as_ref()).is_none() => Some(
            "rclone's imagekit backend requires the account public key, and this \
             profile has none: AeroFTP signs with the private key only, so a profile \
             created in the app does not store it. Create the remote with \
             `rclone config`, using the public key from the ImageKit dashboard."
                .to_string(),
        ),
        // These backends address the server through the host alone, so an empty
        // one used to be written as `url = https://` or `host = `: rclone accepts
        // the section and every call then fails with "no Host in request URL".
        "ftp" | "ftps" | "sftp" if server.host.trim().is_empty() => {
            Some("the profile has no host, which rclone needs to reach the server".to_string())
        }
        "webdav"
            if server.host.trim().is_empty()
                && crate::profile_loader::apply_webdav_profile_defaults(
                    server.provider_id.as_deref(),
                    &server.host,
                )
                .is_none() =>
        {
            Some("the profile has no host, which rclone needs to reach the server".to_string())
        }
        "webdav" => webdav_username_template_problem(server),
        "swift" if swift_auth_url(server).is_none() => Some(
            "the profile has no auth URL, which rclone's swift backend needs as `auth`".to_string(),
        ),
        _ => None,
    }
}

/// The Keystone auth URL of a Swift profile, resolved the way the profile
/// connects: [`crate::profile_loader::profile_connection_extra`] (the CLI, MCP
/// and AeroCloud path) dials an `http(s)` `options.endpoint` when the host has
/// no scheme, and the host otherwise; `SwiftConfig::from_provider_config`
/// then adds `https://` to a host without one. Read from the host alone, a
/// host without a scheme and a different endpoint sent the password to a
/// service the profile never signs in to. `options.endpoint` is also read when
/// the host is empty, for profiles that carry the URL there; Blomp's preset
/// stores the URL as the host.
fn swift_auth_url(server: &RcloneExportServer) -> Option<String> {
    let profile = serde_json::json!({
        "protocol": server.protocol,
        "providerId": server.provider_id,
        "options": server.options,
    });
    let (extra, resolved) = crate::profile_loader::profile_connection_extra(
        &profile,
        crate::providers::ProviderType::Swift,
        &server.host,
    );
    let resolved = resolved.trim();
    let raw = if resolved.is_empty() {
        extra.get("endpoint").map(|e| e.trim()).unwrap_or("")
    } else {
        resolved
    };
    if raw.is_empty() {
        return None;
    }
    // SwiftConfig dials the auth URL as written, even with a stale port field.
    Some(with_http_scheme(raw))
}

/// Whether a Swift profile is Blomp: its preset id, or an auth host under
/// `blomp.com` (the same test the import uses to bring Blomp back).
fn swift_is_blomp(server: &RcloneExportServer) -> bool {
    if server.provider_id.as_deref() == Some("blomp") {
        return true;
    }
    swift_auth_url(server)
        .and_then(|auth| url::Url::parse(&auth).ok())
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| h == "blomp.com" || h.ends_with(".blomp.com"))
}

/// Whether a Swift auth URL names its auth version in the path (`/v1.0`,
/// `/v2.0`, `/v3`, ...), which is how rclone picks the version when
/// `auth_version` is unset.
fn swift_auth_url_has_version(auth: &str) -> bool {
    url::Url::parse(auth).ok().is_some_and(|u| {
        u.path_segments().is_some_and(|mut segments| {
            segments.any(|seg| {
                seg.strip_prefix('v')
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(|c| c.is_ascii_digit())
            })
        })
    })
}

/// Whether a WebDAV host is a local mount-app bridge (Filen Desktop, MEGAcmd),
/// whose HTTP/HTTPS protocol is chosen inside that app.
fn webdav_is_local_bridge(host: &str, port: u32) -> bool {
    u16::try_from(port).is_ok_and(|port| crate::local_bridge::is_local_bridge_authority(host, port))
}

/// The scheme of the WebDAV URL written for a host saved without one. A local
/// mount-app bridge has its protocol chosen in that app, and AeroFTP resolves
/// it at connect regardless of the scheme saved in the profile (#389); an
/// offline export cannot probe, so it writes the bridges' default, plain
/// HTTP, and a note says where to change it. Elsewhere the GUI keeps the
/// user's choice in `options.webdavScheme` (`tls_mode` after normalization);
/// automatic mode follows WebDavConfig::opened_url, including private hosts.
fn webdav_export_scheme(
    host: &str,
    port: u32,
    options: Option<&serde_json::Value>,
) -> &'static str {
    if webdav_is_local_bridge(host, port) {
        return "http";
    }
    let saved = options
        .and_then(|o| o.get("webdavScheme").or_else(|| o.get("tls_mode")))
        .and_then(|v| v.as_str())
        .map(str::to_ascii_lowercase);
    match saved.as_deref() {
        Some("http") => "http",
        Some("https") => "https",
        _ if matches!(port, 0 | 443) => "https",
        _ if port == 80 => "http",
        _ if crate::providers::WebDavConfig::is_local_or_filen_host(host) => "http",
        _ => "https",
    }
}

/// True when the profile turned TLS certificate verification off. The GUI
/// stores `verifyCert` as a bool, and normalization can deliver it as
/// `verify_cert` and as the string "false"; every form is honoured.
fn profile_verify_cert_off(options: Option<&serde_json::Value>) -> bool {
    options
        .and_then(|o| o.get("verify_cert").or_else(|| o.get("verifyCert")))
        .map(|vc| vc.as_bool() == Some(false) || vc.as_str() == Some("false"))
        .unwrap_or(false)
}

/// The line that makes rclone skip certificate verification for one remote of a
/// backend with no such option of its own (WebDAV, S3, Swift). rclone ignores a
/// bare `no_check_certificate = true` in those sections and verifies anyway;
/// only the `override.` form applies the global flag to that remote. Measured
/// with rclone v1.75.2 on 2026-11-06 against self-signed.badssl.com: the bare
/// key still fails with `x509: certificate signed by unknown authority`, the
/// `override.` key reaches the server (WebDAV 405, S3 an XML error page).
const RCLONE_OVERRIDE_NO_CHECK_CERT: &str = "override.no_check_certificate = true\n";

/// The `proton_mode` option of a Proton Drive profile (`cli` when absent).
fn proton_mode_of(server: &RcloneExportServer) -> &str {
    server
        .options
        .as_ref()
        .and_then(|o| o.get("proton_mode"))
        .and_then(|v| v.as_str())
        .unwrap_or("cli")
}

/// The `client_*` lines of the native session the export path injected.
fn proton_session_of(server: &RcloneExportServer) -> Option<[(&'static str, String); 4]> {
    server
        .options
        .as_ref()
        .and_then(|o| o.get(PROTON_SESSION_OPTION))
        .and_then(|v| v.as_str())
        .and_then(aeroftp_proton_session_to_rclone)
}

/// The bucket an S3 profile opens: `S3Config::from_provider_config` trims it
/// on connect, so the alias names the same bucket (written as stored, a
/// leading space sent rclone to another one). A blank one is no bucket. Azure
/// and B2 open their bucket as written, and keep it so in their alias.
fn s3_pinned_bucket(options: Option<&serde_json::Value>) -> Option<&str> {
    options
        .and_then(|o| o.get("bucket"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Write the `alias` remote that opens `remote_name` inside `bucket` (an S3
/// bucket, or a Swift or Azure container, named by `what` in the comments).
/// None of these backends has a config key for it, so without the alias the
/// pinned bucket is lost. Returns the alias name written, or `None` (with a
/// note) when no name near the wanted one is free, or when rclone's config
/// cannot hold the name: it reads a value without the spaces at its end, so
/// `remote = sw:media ` would open `media`, another container.
fn write_bucket_alias(
    names: &mut RcloneNamespace,
    trailing: &mut String,
    notes: &mut String,
    remote_name: &str,
    bucket: &str,
    what: &str,
) -> Option<String> {
    if bucket.ends_with(char::is_whitespace) {
        notes.push_str(&format!(
            "# {what} alias for '{remote_name}' omitted: rclone's config cannot hold '{}', whose name ends in a space\n",
            bucket.replace(['\n', '\r'], " ")
        ));
        return None;
    }
    let desired = s3_bucket_alias_name(remote_name, bucket)?;
    // The alias name is invented by this exporter, so it yields to every
    // real profile name, including one whose section has not been written yet.
    match names.claim_generated(&desired) {
        Some(alias_name) => {
            if alias_name != desired {
                trailing.push_str(&format!(
                    "\n# renamed from '{}': that name is taken by another remote\n",
                    desired
                ));
            }
            let title = what[..1].to_ascii_uppercase() + &what[1..];
            trailing.push_str(&format!(
                "\n# {title}-relative view of '{remote_name}' ({what} '{bucket}').\n\
                 # AeroFTP writes keys at {what} root; address them\n\
                 # as `{alias_name}:` or wrap a crypt remote with `remote = {alias_name}:`.\n"
            ));
            trailing.push_str(&format!("[{}]\n", alias_name));
            trailing.push_str("type = alias\n");
            trailing.push_str(&format!("remote = {}:{}\n", remote_name, bucket));
            Some(alias_name)
        }
        None => {
            notes.push_str(&format!(
                "# {} alias for '{}' omitted: no free remote name near '{}'\n",
                what, remote_name, desired
            ));
            None
        }
    }
}

fn s3_bucket_alias_name(remote_name: &str, bucket: &str) -> Option<String> {
    let alias = sanitize_rclone_remote_name(&format!("{remote_name}-{bucket}"));
    if alias.is_empty() || alias == remote_name {
        None
    } else {
        Some(alias)
    }
}

/// What resolving a crypt section's name produced.
enum CryptName {
    /// A free name: the default `<base>-crypt`, possibly suffixed.
    Free(String),
    /// A name the operator wrote by hand that is already taken. Renaming it
    /// would silently point their `rclone sync <name>:` at something else, so
    /// the overlay is refused instead.
    Taken(String),
}

/// Resolve the name of the crypt section wrapping `base_name`.
///
/// The name the operator chose is used as written or not at all. A default
/// name is this exporter's invention and may be suffixed to get out of the way,
/// which is what the old code could not do: it checked one collision
/// (`name == base_name`) and fell back to `<base>-crypt`, exactly the form that
/// collides with a real profile called `<base>-crypt`. rclone merges duplicate
/// sections key by key, last one wins, so the crypt remote the operator
/// believed they had exported was not there and a sync to that name wrote in
/// the clear.
fn crypt_section_name(
    base_name: &str,
    profile_section: &str,
    options: &serde_json::Value,
    names: &mut RcloneNamespace,
) -> CryptName {
    let requested = sanitize_rclone_remote_name(
        options
            .get("rcloneCryptOverlayName")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    // The operator's name is used only when it is neither the clear remote's
    // section nor the base this crypt wraps. Both of those would make
    // `rclone sync <name>:` point at the crypt while that name is still the
    // clear remote. Root and subfolder fall through to `<base>-crypt` the
    // same way: in a subfolder `base` is the start-folder alias, not the
    // profile section, so comparing only with `base` used to claim the
    // profile's own name and refuse.
    if !requested.is_empty() && requested != base_name && requested != profile_section {
        return if names.claim_exact(&requested) {
            CryptName::Free(requested)
        } else {
            CryptName::Taken(requested)
        };
    }
    match names.claim_generated(&format!("{base_name}-crypt")) {
        Some(name) => CryptName::Free(name),
        None => CryptName::Taken(format!("{base_name}-crypt")),
    }
}

/// The outcome of trying to emit a profile's crypt overlay.
enum CryptSection {
    /// A section was written; it counts as a second exported remote.
    Written,
    /// This profile carries no rclone-crypt overlay.
    None,
    /// The overlay was not written, with the reason to report.
    Refused(String),
}

/// Emit a sibling `[name]` `type = crypt` section when this profile carries
/// an rclone-crypt overlay. Missing password: write the section with a
/// guidance comment instead of a silently broken `password =` line.
fn append_crypt_remote_section(
    output: &mut String,
    base_name: &str,
    profile_section: &str,
    base_root: Option<AliasRoot<'_>>,
    folder: Option<&str>,
    options: Option<&serde_json::Value>,
    names: &mut RcloneNamespace,
) -> CryptSection {
    let opts = match options {
        Some(o) if o.get("rcloneCryptEnabled").and_then(|v| v.as_bool()) == Some(true) => o,
        _ => return CryptSection::None,
    };
    // A stored crypt secret that cannot be read safely (see
    // `bridge_commands::put_stored_crypt_secrets`): no remote beats one with a
    // key AeroFTP does not use.
    if let Some(problem) = opts
        .get("rcloneCryptSecretProblem")
        .and_then(|v| v.as_str())
    {
        return CryptSection::Refused(problem.to_string());
    }
    let remote = crypt_export_remote_target(base_name, profile_section, base_root, folder, opts);
    // rclone reads `remote = nas:/data ` as `nas:/data`, another folder.
    if remote.ends_with(char::is_whitespace) {
        return CryptSection::Refused(format!(
            "it would wrap '{remote}', whose name ends in a space, which rclone's config cannot hold"
        ));
    }
    let requested = sanitize_rclone_remote_name(
        opts.get("rcloneCryptOverlayName")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    let section = match crypt_section_name(base_name, profile_section, opts, names) {
        CryptName::Free(name) => name,
        CryptName::Taken(name) => {
            return CryptSection::Refused(format!(
                "the crypt remote name '{name}' is already used by another remote in this file, \
                 and renaming it would point an existing `rclone sync {name}:` somewhere else. \
                 Rename one of the two in AeroFTP and export again"
            ));
        }
    };
    if !requested.is_empty() && requested != section {
        output.push_str(&format!(
            "# WARNING: `{requested}:` in this file is NOT encrypted; use `{section}:` for the \
             encrypted remote. `{requested}` is the clear remote here, and a crypt cannot share \
             its name.\n"
        ));
    }
    // Never trimmed, not even to decide whether there is one: the key is
    // derived from the secret as it is, spaces and all (a salt of spaces
    // left out would select rclone's default salt), so the exported one must
    // be the same.
    let password = opts
        .get("rcloneCryptPassword")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    // Above the header, where rclone keeps it with this section (see
    // `export_rclone`).
    if password.is_none() {
        output.push_str(
            "# password required but unavailable: store the rclone-crypt\n\
             # overlay password on this profile in AeroFTP and re-export,\n\
             # or run `rclone config` on this remote and set `password`.\n",
        );
    }
    output.push_str(&format!("[{}]\n", section));
    output.push_str("type = crypt\n");
    output.push_str(&format!("remote = {}\n", ini_value(&remote)));
    if let Some(pw) = password {
        output.push_str(&format!(
            "password = {}\n",
            obscure_password(pw).unwrap_or_default()
        ));
    }
    if let Some(pw2) = opts
        .get("rcloneCryptPassword2")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        output.push_str(&format!(
            "password2 = {}\n",
            obscure_password(pw2).unwrap_or_default()
        ));
    }
    if let Some(mode) = opts
        .get("rcloneCryptFilenameEncryption")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        output.push_str(&format!("filename_encryption = {}\n", ini_value(mode)));
    }
    if let Some(dir) = opts
        .get("rcloneCryptDirectoryNameEncryption")
        .and_then(|v| v.as_bool())
    {
        output.push_str(&format!(
            "directory_name_encryption = {}\n",
            if dir { "true" } else { "false" }
        ));
    }
    output.push('\n');
    CryptSection::Written
}

/// A profile, or a profile's crypt overlay, that the export refused to write.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RcloneExportSkip {
    /// The AeroFTP profile name, as the operator knows it.
    pub name: String,
    pub reason: String,
}

/// What an export produced: the remotes written, and what was left out.
///
/// A bare count could not tell "nothing to export" from "everything was
/// refused". An export of only Zoho profiles whose region rclone cannot
/// address returned `Ok(0)`, and the CLI printed a success envelope and exited
/// 0, while the adjacent empty-selection case exits 4: the same outcome for the
/// operator, opposite contracts for anything scripted on top.
#[derive(Debug, Clone, Default)]
pub struct RcloneExportOutcome {
    /// Sections written that rclone will load as usable remotes. A crypt
    /// overlay counts as its own remote, because it is one, and so does the
    /// alias that carries a start folder or a pinned bucket.
    pub exported: usize,
    /// Profiles that reached the file, which is what the GUI and the CLI
    /// report against the number selected: one profile can write three
    /// remotes (its own, an alias, a crypt overlay).
    pub profiles: usize,
    pub skipped: Vec<RcloneExportSkip>,
    /// Profiles exported without part of what they hold, such as a start
    /// folder rclone cannot address: the remote works, from its root.
    pub warnings: Vec<RcloneExportSkip>,
}

impl RcloneExportOutcome {
    fn skip(&mut self, name: &str, reason: &str) {
        self.skipped.push(RcloneExportSkip {
            name: crate::bridge_shared::sanitize_warning_name(name, "rclone remote"),
            reason: reason.to_string(),
        });
    }

    fn warn(&mut self, name: &str, reason: &str) {
        self.warnings.push(RcloneExportSkip {
            name: crate::bridge_shared::sanitize_warning_name(name, "rclone remote"),
            reason: reason.to_string(),
        });
    }
}

/// Highest suffix tried when a name is taken. Reached only by a file with
/// hundreds of profiles sanitizing to one name; refusing beats looping.
const MAX_NAME_SUFFIX: usize = 999;

/// The rclone FTP backend's TLS switches for the mode the connection uses
/// ([`crate::bridge_shared::ftp_tls_mode_for_export`]): `tls` is implicit
/// FTPS and `explicit_tls` is `AUTH TLS`; rclone refuses both at once. It
/// has no "TLS if the server offers it", so that mode requires TLS rather
/// than hand rclone a cleartext session where AeroFTP would have encrypted.
fn rclone_ftp_tls_lines(protocol: &str, options: Option<&serde_json::Value>) -> &'static str {
    // `disable_tls13` travels with either mode, and it is not a workaround for
    // someone else's bug: it is the same decision this client makes for itself,
    // written where rclone can read it.
    //
    // RFC 4217 section 10.2 requires every data connection to resume the SAME
    // TLS session as the control connection, and servers enforce it (vsftpd's
    // `require_ssl_reuse` defaults to on and is usually absent from the config
    // file, so it applies without being written). Under TLS 1.3 a ticket is
    // single-use, so the data connection resumes a DIFFERENT session and the
    // server refuses it. `providers::ftp::make_tls_connector` pins TLS 1.2 for
    // exactly this reason.
    //
    // Measured on 2026-09-19 against the lab vsftpd: rclone with only
    // `explicit_tls` fails the transfer with `426 Failure reading network
    // stream`, and the same rclone with `--ftp-disable-tls13` completes and
    // the bytes land. Exporting the first form hands the user a remote this
    // client knows cannot work against a server that follows the RFC.
    match crate::bridge_shared::ftp_tls_mode_for_export(protocol, options) {
        Some("implicit") => "tls = true\ndisable_tls13 = true\n",
        Some("explicit") | Some("explicit_if_available") => {
            "explicit_tls = true\ndisable_tls13 = true\n"
        }
        _ => "",
    }
}
/// The TLS lines of an FTP remote: the mode ([`rclone_ftp_tls_lines`]) and,
/// when the profile turned certificate verification off, the FTP backend's own
/// `no_check_certificate`. Without it a profile that AeroFTP opens against a
/// shared-hosting certificate issued for another name (measured on 2026-11-06:
/// seven Aruba FTPS profiles) is refused by rclone with `tls: failed to verify
/// certificate`. A cleartext session has no certificate, so nothing is written.
fn push_rclone_ftp_tls(body: &mut String, protocol: &str, options: Option<&serde_json::Value>) {
    let tls = rclone_ftp_tls_lines(protocol, options);
    body.push_str(tls);
    if !tls.is_empty() && profile_verify_cert_off(options) {
        body.push_str("no_check_certificate = true\n");
    }
}

/// Why a WebDAV profile cannot be exported because of its `{username}`
/// template: the server URL (saved, or the preset default an empty host
/// takes) needs a user name the profile does not have. Written as
/// `url = .../dav//` or with the literal placeholder, the remote would dial
/// the wrong address. The start folder and the crypt scope are filled for
/// every protocol by `options_with_filled_folders`.
fn webdav_username_template_problem(server: &RcloneExportServer) -> Option<String> {
    let host = crate::profile_loader::apply_webdav_profile_defaults(
        server.provider_id.as_deref(),
        &server.host,
    )
    .unwrap_or_else(|| server.host.clone());
    // The URL the export writes is the host followed by `basePath`, unless
    // the host carries its own path (then `basePath` is not written, as in
    // the WebDAV section below): a template in a written part must fill.
    let base_path = server
        .options
        .as_ref()
        .and_then(|o| o.get("basePath"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let host_has_own_path =
        crate::providers::types::webdav_host_has_own_path(host.trim().trim_end_matches('/'));
    let url = if host_has_own_path {
        host.clone()
    } else {
        format!("{host}{base_path}")
    };
    crate::connection_manifest::expand_username_in_url(&url, &server.username).err()
}

/// The backends that write the profile's secret into the config in clear
/// (`secret_access_key`, `key`, `private_key`, `api_secret`,
/// `access_token`). Every other backend writes it through `obscure_password`,
/// whose output carries the secret's bytes, edge spaces included, and never
/// starts or ends in a space itself.
const CLEAR_SECRET_BACKENDS: &[&str] = &[
    "s3",
    "azure",
    "swift",
    "backblaze",
    "imagekit",
    "cloudinary",
    "drime",
    "dosya",
];

/// The backends whose section carries the profile's user name (`user`,
/// `account`, `email`, `access_key_id`, `api_key`...) and the ones whose
/// section carries its host. A backend that writes neither (an OAuth one,
/// whose user name is only a label here) is not refused for them.
const USER_NAME_BACKENDS: &[&str] = &[
    "azure",
    "backblaze",
    "cloudinary",
    "filen",
    "ftp",
    "ftps",
    "imagekit",
    "internxt",
    "koofr",
    "mega",
    "opendrive",
    "proton",
    "s3",
    "sftp",
    "swift",
    "webdav",
];
const HOST_BACKENDS: &[&str] = &[
    "ftp", "ftps", "koofr", "pcloud", "s3", "sftp", "swift", "webdav",
];

/// Option values the export copies into the config as written. The bucket is
/// not here: it is written after the colon of an alias (`lead: media`, which
/// rclone keeps), and one that ends in a space leaves the alias out, as the
/// start folder does.
const EXPORTED_OPTION_VALUES: &[(&str, &str)] = &[
    ("region", "region"),
    ("endpoint", "endpoint"),
    ("tenant", "tenant"),
    ("drive_id", "drive id"),
    ("drive_type", "drive type"),
    ("root_folder_id", "root folder id"),
    ("token_endpoint", "token endpoint"),
    ("username", "user name"),
    ("private_key_path", "key file path"),
    ("basePath", "base path"),
    ("filen_api_key", "API key"),
    ("imagekit_public_key", "public key"),
];

/// Option values only some backends write as a value of their own: a
/// Cloudinary profile's bucket is its cloud name (`cloud_name =`), not a
/// bucket after the colon of an alias.
const BACKEND_OPTION_VALUES: &[(&str, &str, &str)] = &[("cloudinary", "bucket", "cloud name")];

/// Why a profile cannot be exported because a value that names its account,
/// its server or its credential starts or ends in a space. rclone reads a
/// config value without the spaces at its ends, so `user = alice ` came back
/// as `alice`: the same URL, another login. The start folder and the crypt
/// scope are handled where they are written (an alias left out, an overlay
/// refused).
fn edge_space_problem(
    proto: &str,
    server: &RcloneExportServer,
    options: Option<&serde_json::Value>,
    password: Option<&str>,
) -> Option<String> {
    // Each value, and whether the connect uses it as written even when it is
    // only spaces (a login, a password), so that rclone, which reads it back
    // empty, would open another account. The other values the connect treats
    // as absent when blank, as the export does (a default region, the
    // preset's server).
    let mut values: Vec<(&str, &str, bool)> = Vec::new();
    if USER_NAME_BACKENDS.contains(&proto) {
        values.push(("user name", server.username.as_str(), true));
    }
    if HOST_BACKENDS.contains(&proto) {
        values.push(("host", server.host.as_str(), false));
    }
    if let Some(options) = options {
        for (key, what) in EXPORTED_OPTION_VALUES {
            if let Some(value) = options.get(*key).and_then(|v| v.as_str()) {
                values.push((what, value, false));
            }
        }
        for (backend, key, what) in BACKEND_OPTION_VALUES {
            if *backend == proto {
                if let Some(value) = options.get(*key).and_then(|v| v.as_str()) {
                    values.push((what, value, false));
                }
            }
        }
    }
    if CLEAR_SECRET_BACKENDS.contains(&proto) {
        if let Some(secret) = password {
            values.push(("secret", secret, true));
        }
    }
    values.into_iter().find_map(|(what, value, as_written)| {
        if value.trim() == value {
            None
        } else if !value.trim().is_empty() {
            Some(format!(
                "its {what} starts or ends in a space, which rclone's config cannot hold: \
                     rclone would read it back without the space"
            ))
        } else if as_written {
            Some(format!(
                "its {what} is only spaces, which rclone's config cannot hold: \
                     rclone would read it back empty"
            ))
        } else {
            None
        }
    })
}

/// The profile's options with its start folder and, when the overlay is
/// exported, its crypt scope filled for every protocol
/// (`bridge_shared::export_start_folder`), as the connect opens them. The
/// WebDAV URL is checked apart (`webdav_username_template_problem`). An
/// `Err` is the reason the profile is skipped. A disabled overlay with a
/// stale template does not block the clear remote: its scope is not written.
fn options_with_filled_folders(
    server: &RcloneExportServer,
) -> Result<Option<serde_json::Value>, String> {
    let Some(mut options) = server.options.clone() else {
        return Ok(None);
    };
    let crypt_enabled = options.get("rcloneCryptEnabled").and_then(|v| v.as_bool()) == Some(true);
    for key in ["initial_path", "rcloneCryptOverlayScope"] {
        if key == "rcloneCryptOverlayScope" && !crypt_enabled {
            continue;
        }
        if let Some(path) = options.get(key).and_then(|v| v.as_str()) {
            let filled = crate::bridge_shared::export_start_folder(path, &server.username)?;
            options[key] = serde_json::Value::String(filled);
        }
    }
    // An imported crypt target (`name:path` or a bare path) takes precedence
    // over the scope (`crypt_export_remote_target`): its path is filled too,
    // the remote name kept.
    if crypt_enabled {
        if let Some(existing) = options.get("rcloneCryptRemote").and_then(|v| v.as_str()) {
            let filled = match existing.split_once(':') {
                Some((name, path)) => format!(
                    "{name}:{}",
                    crate::bridge_shared::export_start_folder(path, &server.username)?
                ),
                None => crate::bridge_shared::export_start_folder(existing, &server.username)?,
            };
            options["rcloneCryptRemote"] = serde_json::Value::String(filled);
        }
    }
    Ok(Some(options))
}

/// The start folder of a WebDAV profile as a path under the URL its remote
/// was written with. The URL already ends in the DAV collection (a Nextcloud
/// `/remote.php/dav/files/<user>/`, a `basePath`), and Nextcloud-derived
/// presets keep that same collection, `{username}` included, as their start
/// folder. Taken verbatim, the alias opened the collection inside itself, with
/// a literal `{username}`, and rclone answered "directory not found"
/// (measured on 2026-11-06 with TAB.DIGITAL and a lab Nextcloud). Empty when
/// the start folder is the collection itself, so no alias is needed.
fn webdav_alias_path(url: &str, initial_path: &str, username: &str) -> String {
    // The URL holds its path percent-encoded (`/team%20docs/`) and the start
    // folder decoded (`/team docs/Photos`), so the URL's is decoded before the
    // two are compared; compared as written, the collection stayed in the
    // alias path.
    let decoded = |p: &str| {
        percent_encoding::percent_decode_str(p)
            .decode_utf8()
            .map(|d| d.into_owned())
            .unwrap_or_else(|_| p.to_string())
    };
    let trim = |p: &str| p.trim_matches('/').to_string();
    // A user name that cannot fill the template was refused before the
    // export reached this point (`webdav_username_template_problem`).
    let start = trim(
        &crate::connection_manifest::expand_username_in_path(initial_path, username)
            .unwrap_or_else(|_| initial_path.to_string()),
    );
    let url_path = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url)
        .split_once('/')
        .map(|(_, path)| trim(&decoded(path)))
        .unwrap_or_default();
    if url_path.is_empty() || start == url_path {
        return if url_path.is_empty() {
            start
        } else {
            String::new()
        };
    }
    match start.strip_prefix(&format!("{url_path}/")) {
        Some(rest) => rest.to_string(),
        None => start,
    }
}

/// An sftp overlay scope saved under the login folder (`/~/projects/vault`)
/// as a path from that folder (`/projects/vault`), the form the alias and the
/// sftp remote use; `None` for a scope that is not under `~`.
fn sftp_login_relative_scope(scope: &str) -> Option<String> {
    let rest = scope.trim_start_matches('/').strip_prefix('~')?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("/{}", rest.trim_start_matches('/')))
}

/// The section names of one exported file.
///
/// rclone merges duplicate sections key by key with the last one winning, so a
/// name emitted twice does not produce two remotes: it produces one, made of
/// both. That is how a crypt overlay could vanish into the S3 remote named
/// after it. Two spaces of names feed the same file, the profiles' own and the
/// ones this exporter invents (`<base>-<bucket>` aliases, `<base>-crypt`
/// overlays), and the sanitizer maps distinct profile names onto the same
/// output as well, so uniqueness has to be owned in one place for the whole
/// file rather than checked one collision at a time.
struct RcloneNamespace {
    /// Every profile's own sanitized name, known before the first section is
    /// written so a generated name cannot take one a later profile still needs.
    reserved: HashSet<String>,
    /// Names actually written so far.
    used: HashSet<String>,
}

impl RcloneNamespace {
    fn new(servers: &[RcloneExportServer]) -> Self {
        let reserved = servers
            .iter()
            .map(|s| sanitize_rclone_remote_name(&s.name))
            .filter(|n| !n.is_empty())
            .collect();
        Self {
            reserved,
            used: HashSet::new(),
        }
    }

    /// A profile's own name. It yields only to a section already written, never
    /// to a name this exporter invented.
    fn claim_profile(&mut self, base: &str) -> Option<String> {
        self.claim(base, false)
    }

    /// A name this exporter invents. It also steps aside for every profile
    /// name, including profiles whose section has not been written yet.
    fn claim_generated(&mut self, base: &str) -> Option<String> {
        self.claim(base, true)
    }

    /// Whether `candidate` and a section of this file would be ancestor and
    /// descendant. rclone's config parser (goconfig) reads a key that `[a.b]`
    /// lacks from `[a]`, the section before its last dot, so `[Lab.x]` with no
    /// `pass` logs in to its own host with `[Lab]`'s password (measured on
    /// rclone 1.75.2 against a local FTP listener, 2026-11-06). A name whose
    /// dot-prefix is a section, or will be one (a profile still to write), is
    /// the descendant; a name that is the dot-prefix of a section already
    /// written would become the ancestor. `above_reserved` also counts the
    /// profiles still to write as descendants, for a name that must not push
    /// one aside: an overlay or generated `vault` written before the profile
    /// `vault.team` turned that profile into `vault-team`, which commands
    /// using `vault.team:` no longer address.
    fn dotted_kin(&self, candidate: &str, above_reserved: bool) -> bool {
        let ancestor_taken = candidate.match_indices('.').any(|(i, _)| {
            let prefix = &candidate[..i];
            self.used.contains(prefix) || self.reserved.contains(prefix)
        });
        let below = format!("{candidate}.");
        ancestor_taken
            || self.used.iter().any(|u| u.starts_with(&below))
            || (above_reserved && self.reserved.iter().any(|r| r.starts_with(&below)))
    }

    /// A name the operator wrote by hand: taken exactly, or not at all.
    fn claim_exact(&mut self, name: &str) -> bool {
        if self.used.contains(name) || self.reserved.contains(name) || self.dotted_kin(name, true) {
            return false;
        }
        self.used.insert(name.to_string());
        true
    }

    /// Give a name back. Used when a profile turns out to write no section, so
    /// it cannot push a later profile onto a suffix for nothing.
    fn release(&mut self, name: &str) {
        self.used.remove(name);
    }

    fn claim(&mut self, base: &str, avoid_reserved: bool) -> Option<String> {
        // A descendant gives up its dots: a suffix alone keeps it under the
        // same ancestor (`Lab.x-2` still reads `[Lab]`). The undotted name is
        // one this exporter invents, so it steps aside for every profile name:
        // taken as it was, `Lab.x` became `Lab-x` and the real `Lab-x` moved
        // to `Lab-x-2`, where existing commands no longer find it.
        let undotted;
        let (base, avoid_reserved) = if self.dotted_kin(base, avoid_reserved) {
            undotted = base.replace('.', "-");
            (undotted.as_str(), true)
        } else {
            (base, avoid_reserved)
        };
        let free = |me: &Self, candidate: &str| {
            !me.used.contains(candidate)
                && !(avoid_reserved && me.reserved.contains(candidate))
                && !me.dotted_kin(candidate, avoid_reserved)
        };
        if free(self, base) {
            self.used.insert(base.to_string());
            return Some(base.to_string());
        }
        for suffix in 2..=MAX_NAME_SUFFIX {
            let candidate = format!("{base}-{suffix}");
            if free(self, &candidate) {
                self.used.insert(candidate.clone());
                return Some(candidate);
            }
        }
        None
    }
}

pub fn export_rclone(
    servers: &[RcloneExportServer],
    passwords: &HashMap<String, String>,
    file_path: &Path,
) -> Result<RcloneExportOutcome, String> {
    let mut output = String::new();
    // The version tells a later import which fields this build wrote obscured
    // (see `aeroftp_export_header`).
    output.push_str(&format!(
        "# Generated by AeroFTP {} - https://aeroftp.app\n",
        env!("CARGO_PKG_VERSION")
    ));
    output.push_str(&format!(
        "# Exported: {}\n# Use rclone 1.76.0 or newer: https://github.com/rclone/rclone/security/advisories\n\n",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    ));

    let mut outcome = RcloneExportOutcome::default();
    // Owns the section names of the whole file, real profile names reserved up
    // front so a generated one cannot take a name a later profile still needs.
    let mut names = RcloneNamespace::new(servers);

    for server in servers {
        // A kDrive profile is validated as stored, before the sanitizer
        // below strips CR/LF: a drive ID or token carrying a line break is
        // refused, not cleaned, before this profile claims a section name.
        let kdrive_credentials = (server.protocol.as_deref() == Some("kdrive")).then(|| {
            kdrive_export_credentials(
                server,
                crate::bridge_shared::export_secret(passwords, &server.id),
            )
        });
        // A line break is part of a folder name to the server, and rclone's
        // config cannot hold one; the sanitizer below drops it, which would
        // name another folder, so the paths are read here, as stored: a
        // start folder or crypt folder with one is not written.
        let path_breaks = |key: &str| {
            server
                .options
                .as_ref()
                .and_then(|o| o.get(key))
                .and_then(|v| v.as_str())
                .is_some_and(|p| p.contains(['\r', '\n']))
        };
        let start_broken = path_breaks("initial_path");
        // The crypt target follows `crypt_export_remote_target`'s precedence:
        // an imported `rcloneCryptRemote` names it, and the overlay scope is
        // then unused, so a line break in that scope refuses nothing.
        let imported_crypt_remote = server
            .options
            .as_ref()
            .and_then(|o| o.get("rcloneCryptRemote"))
            .and_then(|v| v.as_str())
            // Trimmed only to tell an empty target, as the selector does; the
            // line break is looked for in the value as saved, edges included.
            .filter(|s| !s.trim().is_empty());
        let crypt_broken = start_broken
            || match imported_crypt_remote {
                Some(remote) => remote.contains(['\r', '\n']),
                None => path_breaks("rcloneCryptOverlayScope"),
            };
        // INI value safety: clean every free-text field before it is written so
        // a crafted host/username/option can never forge a new [section].
        // Removing line breaks from a stored option must never turn it into consent.
        let original_options = server.options.as_ref();
        let server = sanitize_export_server(server);
        let server = &server;
        let proto = server.protocol.as_deref().unwrap_or("ftp");
        let options = server.options.as_ref();
        let password = crate::bridge_shared::export_secret(passwords, &server.id);

        // Sanitize remote name to rclone's own naming rules, not just INI
        // safety: rclone refuses names outside `^[\w.+@ -]+$`, so profiles
        // like "axpbuntu-remote (admin)" previously produced a config
        // rclone could not load at all.
        let sanitized = sanitize_rclone_remote_name(&server.name);
        if sanitized.is_empty() {
            outcome.skip(
                &server.name,
                "profile name has no characters rclone accepts in a remote name",
            );
            continue;
        }

        if let Some(Err(reason)) = &kdrive_credentials {
            output.push_str(&format!(
                "# skipped profile '{}': {}\n\n",
                sanitized, reason
            ));
            outcome.skip(&server.name, reason);
            continue;
        }

        // rclone's zoho backend interpolates `region` as the TLD in
        // accounts.zoho.{region}. Skip profiles whose AeroFTP slug cannot
        // be expressed that way (Canada's zohocloud.ca, unknown garbage)
        // rather than writing a remote rclone will never reach.
        if proto == "zohoworkdrive" {
            let region = options
                .and_then(|o| o.get("region"))
                .and_then(|v| v.as_str())
                .unwrap_or("us");
            if zoho_region_to_rclone(region).is_none() {
                let reason = format!(
                    "rclone's zoho backend cannot address region '{}'",
                    region.replace(['\n', '\r'], " ")
                );
                output.push_str(&format!(
                    "# skipped Zoho profile '{}': {}\n\n",
                    sanitized, reason
                ));
                outcome.skip(&server.name, &reason);
                continue;
            }
            // rclone's zoho backend cannot list a remote without the
            // privatespace id: it answers F6016 "URL Rule is not configured".
            // The id is normally discovered live before the export, but that
            // discovery returns silently on failed auth, on no network and on
            // timeout, so a profile can reach here without one. Writing the
            // section anyway produces a remote that lists nothing and reports
            // itself as exported, which is worse than not writing it.
            let has_root = options
                .and_then(|o| o.get("root_folder_id"))
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !has_root {
                let reason = "Zoho root_folder_id is unknown (discovery unavailable): \
                              rclone would answer F6016 on every listing. Connect the \
                              profile in AeroFTP once, then export again."
                    .to_string();
                output.push_str(&format!(
                    "# skipped Zoho profile '{}': {}\n\n",
                    sanitized, reason
                ));
                outcome.skip(&server.name, &reason);
                continue;
            }
        }

        if let Some(reason) = rclone_required_field_missing(proto, server) {
            output.push_str(&format!(
                "# skipped profile '{}': {}\n\n",
                sanitized, reason
            ));
            outcome.skip(&server.name, &reason);
            continue;
        }
        // The start folder and the crypt scope as the profile opens them, for
        // every protocol: an sftp or ftp alias written from the stored path
        // reached rclone as `nas:/home/{username}/backup`.
        let filled_options = match options_with_filled_folders(server) {
            Ok(filled) => filled,
            Err(reason) => {
                output.push_str(&format!(
                    "# skipped profile '{}': {}\n\n",
                    sanitized, reason
                ));
                outcome.skip(&server.name, &reason);
                continue;
            }
        };
        let options = filled_options.as_ref();
        if let Some(reason) = edge_space_problem(proto, server, options, password) {
            output.push_str(&format!(
                "# skipped profile '{}': {}\n\n",
                sanitized, reason
            ));
            outcome.skip(&server.name, &reason);
            continue;
        }

        // The name this section will carry. A real profile name yields only to
        // a section already written, never to a name this exporter invented.
        let remote_name = match names.claim_profile(&sanitized) {
            Some(name) => name,
            None => {
                outcome.skip(&server.name, "no free rclone remote name for this profile");
                continue;
            }
        };

        // The body is built before anything is written, so there is no order of
        // statements in which a `[section]` header can reach the file without
        // the `type =` line that gives it a backend: rclone loads such a section
        // as a remote with no backend at all.
        let mut body = String::new();
        // Guidance for this remote, written ABOVE its `[section]` header:
        // rclone keeps a comment with the section that follows it, so one
        // written inside the body moves under the next remote the first time
        // rclone rewrites the file (measured on rclone v1.75.1).
        let mut notes = String::new();
        // Sections this profile emits after its own (the S3 bucket alias).
        let mut trailing = String::new();
        // What a crypt overlay on this profile must wrap. The S3 arm points it
        // at the bucket alias, since wrapping the raw s3 remote makes rclone
        // look for a bucket named after the overlay path.
        let mut crypt_base = remote_name.clone();
        // The folder of the clear remote that `crypt_base` points at when it
        // is an alias (a pinned bucket, the start folder).
        let mut crypt_base_root: Option<String> = None;
        // Set where `crypt_base_root` is a start folder rather than a bucket.
        let mut crypt_root_is_folder = false;
        // That folder when its alias could not be written: an overlay scope is
        // relative to it, so the crypt wraps the clear remote there.
        let mut crypt_folder: Option<String> = None;
        // The URL a WebDAV remote was written with: its path is already the
        // root rclone lists, so the start-folder alias is relative to it.
        let mut webdav_url: Option<String> = None;

        match proto {
            "ftp" => {
                body.push_str("type = ftp\n");
                body.push_str(&format!("host = {}\n", server.host));
                body.push_str(&format!("port = {}\n", server.port));
                body.push_str(&format!("user = {}\n", server.username));
                // An `ftp` profile may still connect with TLS (`tlsMode`).
                push_rclone_ftp_tls(&mut body, proto, server.options.as_ref());
                if let Some(pw) = password {
                    body.push_str(&format!(
                        "pass = {}\n",
                        obscure_password(pw).unwrap_or_default()
                    ));
                }
            }
            "ftps" => {
                body.push_str("type = ftp\n");
                body.push_str(&format!("host = {}\n", server.host));
                body.push_str(&format!("port = {}\n", server.port));
                body.push_str(&format!("user = {}\n", server.username));
                push_rclone_ftp_tls(&mut body, proto, server.options.as_ref());
                if let Some(pw) = password {
                    body.push_str(&format!(
                        "pass = {}\n",
                        obscure_password(pw).unwrap_or_default()
                    ));
                }
            }
            "sftp" => {
                body.push_str("type = sftp\n");
                body.push_str(&format!("host = {}\n", server.host));
                body.push_str(&format!("port = {}\n", server.port));
                body.push_str(&format!("user = {}\n", server.username));
                // AeroFTP verifies the server key against ~/.ssh/known_hosts
                // (russh `check_known_hosts`); an rclone remote without this key
                // performs no host-key validation at all and says so on every
                // run. Point it at the same file so the exported remote keeps
                // the trust the profile had (rclone expands the leading `~`).
                body.push_str("known_hosts_file = ~/.ssh/known_hosts\n");
                if let Some(pw) = password.filter(|p| !p.is_empty()) {
                    body.push_str(&format!(
                        "pass = {}\n",
                        obscure_password(pw).unwrap_or_default()
                    ));
                }
                // SFTP key auth: AeroFTP stores the private key as a file
                // path in `options.private_key_path` (+ optional
                // `key_passphrase`). Exporting these key-auth profiles as
                // password-only made rclone fail SSH auth even though
                // `aeroftp-cli connect` succeeded with the key. We emit a
                // `key_file` reference (no private-key bytes are copied
                // into the plaintext config).
                if let Some(opts) = options {
                    if let Some(key_file) = opts
                        .get("private_key_path")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        body.push_str(&format!("key_file = {}\n", key_file));
                    }
                    if let Some(key_pass) = opts
                        .get("key_passphrase")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        // rclone requires key_file_pass obscured, like `pass`.
                        body.push_str(&format!(
                            "key_file_pass = {}\n",
                            obscure_password(key_pass).unwrap_or_default()
                        ));
                    }
                }
            }
            "s3" => {
                body.push_str("type = s3\n");
                // AeroFTP persists empty directories as `<key>/` objects.
                // rclone must recognize them, including the purge root's own
                // marker, instead of constructing a DELETE for `<key>//`.
                body.push_str("directory_markers = true\n");
                notes.push_str(
                    "# Keep directory_markers enabled so rclone can delete empty AeroFTP folders.\n\
                     # This can add a request per uploaded file. If you do not need empty folders,\n\
                     # use --s3-directory-markers=false on that rclone copy command only.\n",
                );
                // A stored alias (`fastly-object-storage`, `backblaze-b2`) exports
                // as its preset, with the preset's region and addressing.
                let provider_id = crate::connection_manifest::canonical_preset_id(
                    server.provider_id.as_deref().unwrap_or("custom-s3"),
                );
                // A Custom S3 profile on the host of one of these vendors needs
                // what their preset writes: rclone cannot sign for them without.
                let provider_id = match provider_id {
                    "custom-s3" => s3_export_endpoint(provider_id, &server.host, options)
                        .map(|endpoint| {
                            crate::bridge_shared::map_s3_provider_from_endpoint(&endpoint)
                        })
                        .filter(|preset| signs_with_preset_region(preset))
                        .unwrap_or(provider_id),
                    preset => preset,
                };
                // rclone S3 backend providers: see `rclone help backend s3`.
                // Names are case-sensitive; "Other" forces the generic
                // signature path which works for unknown S3-compatible
                // endpoints but skips provider-specific quirks.
                let rclone_provider = match provider_id {
                    "amazon-s3" | "aws-s3" => "AWS",
                    "cloudflare-r2" => "Cloudflare",
                    "digitalocean-spaces" => "DigitalOcean",
                    "wasabi" => "Wasabi",
                    // B2's S3 API uses the generic backend. "Backblaze" is
                    // not a valid rclone S3 provider (native B2 is type=b2).
                    "backblaze" | "backblaze-b2" => "Other",
                    "linode-object-storage" => "Linode",
                    "scaleway" => "Scaleway",
                    "ibm-cos" => "IBMCOS",
                    "storj" => "Storj",
                    "idrive-e2" => "IDrive",
                    "minio" => "Minio",
                    "ionos-s3" => "IONOS",
                    "alibaba-oss" => "Alibaba",
                    "tencent-cos" => "TencentCOS",
                    "qiniu-kodo" => "Qiniu",
                    "google-cloud-storage" => "GCS",
                    // Filebase has no native rclone S3 provider token; the
                    // generic "Other" signature path works with its endpoint.
                    "filebase" => "Other",
                    // Tigris has no rclone provider token either (checked
                    // 2026-11-05); "Other" plus an explicit region and
                    // addressing style, written below, keeps rclone on the
                    // virtual-host path Tigris documents.
                    "tigris" => "Other",
                    // Fastly Object Storage has its own provider token since
                    // rclone 1.74.0 (it sets path-style and the opaque-ETag
                    // quirk). An older rclone rejects the name; the bridge does
                    // not check the installed version, so the docs say so.
                    "fastly" => "Fastly",
                    _ => "Other",
                };
                body.push_str(&format!("provider = {}\n", rclone_provider));
                body.push_str(&format!("access_key_id = {}\n", server.username));
                if let Some(pw) = password {
                    // S3 `secret_access_key` is NOT a `IsPassword: true`
                    // field in rclone's backend definition: it must be
                    // emitted in plain form. Obscuring it produces an
                    // `AWS4-HMAC-SHA256` signature mismatch on every
                    // request because rclone hashes the obscured string
                    // verbatim instead of reversing it first.
                    body.push_str(&format!("secret_access_key = {}\n", ini_value(pw)));
                }
                let mut pinned_bucket: Option<String> = None;
                let mut verify_cert_off = false;
                let mut region_written = false;
                let mut path_style_option: Option<bool> = None;
                // The region the endpoint names wins over a stored one on every
                // preset but Tigris, Fastly and the bundle presets, which choose
                // theirs below. `None` (blank or absent everywhere) keeps the
                // stored write below so those profiles export as before.
                let export_region = (provider_id != "tigris"
                    && provider_id != "fastly"
                    && !signs_with_preset_region(provider_id))
                .then(|| {
                    crate::bridge_shared::s3_export_region(&server.host, options, Some(provider_id))
                })
                .flatten();
                if let Some(region) = export_region {
                    body.push_str(&format!("region = {}\n", ini_value(&region)));
                    region_written = true;
                }
                if let Some(opts) = options {
                    if !region_written {
                        if let Some(region) = opts.get("region").and_then(|v| v.as_str()) {
                            // A blank region on a preset whose default it is not
                            // is no region: it gets the preset's value written
                            // below. Fastly and the bundle presets choose their
                            // region below, where the endpoint's label wins.
                            if provider_id != "fastly"
                                && !signs_with_preset_region(provider_id)
                                && !(provider_id == "tigris" && region.trim().is_empty())
                            {
                                body.push_str(&format!("region = {}\n", region));
                                region_written = true;
                            }
                        }
                    }
                    // The GUI stores a bool; a normalised profile may carry the
                    // string, as `verify_cert` can.
                    path_style_option = opts
                        .get("pathStyle")
                        .or_else(|| opts.get("path_style"))
                        .and_then(|v| {
                            v.as_bool().or_else(|| {
                                match v.as_str()?.trim().to_ascii_lowercase().as_str() {
                                    "true" => Some(true),
                                    "false" => Some(false),
                                    _ => None,
                                }
                            })
                        });
                    if let Some(b) = s3_pinned_bucket(options) {
                        pinned_bucket = Some(b.to_string());
                    }
                    verify_cert_off = profile_verify_cert_off(Some(opts));
                }

                let resolved_endpoint = s3_export_endpoint(provider_id, &server.host, options);

                // A service preset with no endpoint anywhere: rclone would
                // send this service's key to Amazon. The connection refuses
                // the profile, so the export skips it with the same reason.
                if resolved_endpoint.is_none() {
                    if let Some(reason) =
                        crate::providers::types::s3_preset_without_endpoint_reason(provider_id)
                    {
                        output.push_str(&format!(
                            "# skipped profile '{}': {}\n\n",
                            sanitized, reason
                        ));
                        outcome.skip(&server.name, &reason);
                        names.release(&remote_name);
                        continue;
                    }
                }

                // Fastly signs with the host label as the region. A parsable
                // endpoint wins over a mismatched stored value; otherwise the
                // stored region stays, with the preset's Frankfurt as default.
                let fastly_region = (provider_id == "fastly").then(|| {
                    resolved_endpoint
                        .as_deref()
                        .and_then(|e| crate::profile_loader::s3_region_from_endpoint("fastly", e))
                        .or_else(|| {
                            options
                                .and_then(|opts| opts.get("region"))
                                .and_then(|v| v.as_str())
                                .filter(|region| !region.trim().is_empty())
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| "eu-central-1".to_string())
                });

                // The region the bundle's path-style presets sign with, in
                // the order the connect path applies (`apply_s3_profile_defaults`):
                // the endpoint's label when the preset's template names one,
                // which wins over a mismatched stored value, then the stored
                // region, then the preset's manifest default, read through the
                // same resolver so the manifest stays the only owner.
                let bundle_region = signs_with_preset_region(provider_id)
                    .then(|| {
                        resolved_endpoint
                            .as_deref()
                            .and_then(|e| {
                                crate::profile_loader::s3_region_from_endpoint(provider_id, e)
                            })
                            .or_else(|| {
                                options
                                    .and_then(|opts| opts.get("region"))
                                    .and_then(|v| v.as_str())
                                    .filter(|region| !region.trim().is_empty())
                                    .map(str::to_string)
                            })
                            .or_else(|| {
                                let mut probe: HashMap<String, String> = HashMap::new();
                                crate::profile_loader::apply_s3_profile_defaults(
                                    &mut probe,
                                    Some(provider_id),
                                    "",
                                );
                                probe.get("region").cloned()
                            })
                    })
                    .flatten();

                let exported_endpoint = resolved_endpoint.clone();
                if let Some(endpoint) = resolved_endpoint {
                    let endpoint = s3_profile_url(&endpoint, server.port);
                    if crate::profile_export::endpoint_needs_cleartext_consent(Some(&endpoint))
                        && !s3_export_cleartext_allowed(original_options)
                    {
                        let reason = "S3 over HTTP outside this machine requires explicit cleartext consent in the profile or an HTTPS endpoint";
                        output.push_str(&format!("# skipped profile '{sanitized}': {reason}\n\n"));
                        outcome.skip(&server.name, reason);
                        names.release(&remote_name);
                        continue;
                    }
                    body.push_str(&format!("endpoint = {}\n", endpoint));

                    // Local self-signed bridges (Filen Desktop S3 at
                    // https://127.0.0.1:1800) present a certificate without IP
                    // SANs that rclone rejects by default; AeroFTP itself
                    // accepts invalid certs on loopback. Honour an explicit
                    // verify_cert=false from the profile too. The s3 backend has
                    // no such option, hence the `override.` form.
                    if verify_cert_off || endpoint_stays_on_this_machine(&endpoint) {
                        body.push_str(RCLONE_OVERRIDE_NO_CHECK_CERT);
                    }
                }

                // `Other` carries no vendor defaults, and rclone's own default
                // for `force_path_style` is true. Tigris documents virtual-host
                // addressing with region `auto`, so say both explicitly; a
                // profile that stored an addressing choice keeps it.
                if provider_id == "tigris" {
                    if !region_written {
                        body.push_str("region = auto\n");
                    }
                    // rclone cannot reach a bucket with dots in its name over
                    // virtual-host addressing (the wildcard certificate covers
                    // one label), so a pinned dotted bucket defaults to
                    // path-style when no choice was stored.
                    let dotted_bucket = pinned_bucket.as_deref().is_some_and(|b| b.contains('.'));
                    body.push_str(&format!(
                        "force_path_style = {}\n",
                        path_style_option.unwrap_or(dotted_bucket)
                    ));
                }

                // The Fastly provider already implies path-style, but the choice
                // is written out so an older profile and a newer rclone agree;
                // a stored choice wins.
                if let Some(region) = &fastly_region {
                    if !region_written {
                        body.push_str(&format!("region = {region}\n"));
                    }
                    body.push_str(&format!(
                        "force_path_style = {}\n",
                        path_style_option.unwrap_or(true)
                    ));
                }

                // Dosya, STRG, Telnyx, Edge Storage, Altare U3, Scaleway and
                // Akamai are path-style presets whose region rclone would otherwise
                // default to `us-east-1`, which none of them signs with. Say
                // the region and the addressing out loud, as for Tigris and
                // Fastly; a stored choice wins, and a stored `false` is
                // written by the general rule below.
                if signs_with_preset_region(provider_id) {
                    if !region_written {
                        if let Some(region) = &bundle_region {
                            body.push_str(&format!("region = {region}\n"));
                        }
                    }
                    if path_style_option != Some(false) {
                        body.push_str(&format!(
                            "force_path_style = {}\n",
                            path_style_option.unwrap_or(true)
                        ));
                    }
                    // Keys that cannot create buckets, or vendors that ask
                    // for the flag: rclone would otherwise probe the bucket
                    // with a HeadBucket the account may not run.
                    if matches!(provider_id, "dosya-s3" | "altare-u3" | "strg") {
                        body.push_str("no_check_bucket = true\n");
                    }
                    // Dosya's gateway rewrites Accept-Encoding, which breaks
                    // the signature rclone computes over the request; the
                    // vendor's rclone page documents the flag.
                    if provider_id == "dosya-s3" {
                        body.push_str("sign_accept_encoding = false\n");
                    }
                }

                // How the vendor behind the endpoint takes an upload, from the
                // table the app sizes its own with: rclone's 200 MiB cutoff
                // sends Dosya one body its gateway refuses, and Telnyx
                // eu-central-1 a multipart upload it does not have.
                let limits = crate::providers::s3_vendor_limits::S3VendorLimits::for_endpoint(
                    exported_endpoint.as_deref(),
                );
                if !limits.multipart {
                    // 5 GiB is the highest cutoff rclone takes; the switch also
                    // covers a larger file and the multi-thread copy (rclone 1.76.1).
                    body.push_str("upload_cutoff = 5Gi\nuse_multipart_uploads = false\n");
                } else {
                    let mib = |bytes: usize| bytes / (1024 * 1024);
                    if let Some(cutoff) = limits.multipart_threshold {
                        body.push_str(&format!("upload_cutoff = {}Mi\n", mib(cutoff)));
                    }
                    if let Some(part) = limits.part_size {
                        body.push_str(&format!("chunk_size = {}Mi\n", mib(part)));
                    }
                }

                // rclone defaults `force_path_style` to true, so a profile of
                // any other provider (Coritan, generic S3) that stored
                // virtual-host addressing says so, or the round trip turns
                // it back into path-style.
                if provider_id != "tigris"
                    && fastly_region.is_none()
                    && path_style_option == Some(false)
                {
                    body.push_str("force_path_style = false\n");
                }

                // Bucket reconciliation. The s3 backend has no `bucket` config
                // key: it is silently ignored, so a profile-pinned bucket used
                // to round-trip wrong (objects written by AeroFTP at key
                // `<obj>` in bucket `<b>` were only reachable as
                // `<remote>:<b>/<obj>`, while `<remote>:` gave "directory not
                // found"). When the profile pins a bucket we emit an `alias`
                // remote whose path is exactly `<remote>:<bucket>`, so the
                // alias addresses objects bucket-relative, identical to how
                // the AeroFTP S3 client writes keys (drop-in for crypt/sync).
                if let Some(bucket) = pinned_bucket {
                    match write_bucket_alias(
                        &mut names,
                        &mut trailing,
                        &mut notes,
                        &remote_name,
                        &bucket,
                        "bucket",
                    ) {
                        // A crypt overlay must wrap the alias, not the raw s3
                        // remote, and it must wrap the name that was written.
                        Some(alias_name) => {
                            crypt_base = alias_name;
                            crypt_base_root = Some(bucket);
                        }
                        None => crypt_folder = Some(bucket),
                    }
                }
            }
            "webdav" => {
                body.push_str("type = webdav\n");
                // The connect guard refuses a Puter profile holding an email
                // in the username field; the export must skip it with the
                // same reason (one guard in providers::types), never write a
                // `url = https://dav.puter.com/<email>` rclone cannot dial.
                if let Err(reason) = crate::providers::types::puter_export_username_guard(
                    server.provider_id.as_deref(),
                    &server.username,
                ) {
                    output.push_str(&format!(
                        "# skipped profile '{}': {}\n\n",
                        sanitized, reason
                    ));
                    outcome.skip(&server.name, &reason);
                    names.release(&remote_name);
                    continue;
                }
                // Nextcloud-derived presets (TAB.DIGITAL, FeliCloud, Murena,
                // generic Nextcloud) speak the same WebDAV dialect as upstream
                // Nextcloud. Mapping them to vendor=nextcloud lets rclone
                // use the correct chunked-upload + checksum behaviour.
                let vendor = match server.provider_id.as_deref() {
                    Some("nextcloud")
                    | Some("nextcloud-webdav")
                    | Some("tabdigital")
                    | Some("tabdigital-webdav")
                    | Some("felicloud")
                    | Some("felicloud-webdav")
                    | Some("murena") => "nextcloud",
                    Some("owncloud") | Some("owncloud-webdav") => "owncloud",
                    _ => "other",
                };
                let base_path = options
                    .and_then(|o| o.get("basePath"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                // A preset's default host (LifetimeCloud's `dav/{username}/`)
                // stands in for a blank one; its base path then comes from it.
                let default_host = crate::profile_loader::apply_webdav_profile_defaults(
                    server.provider_id.as_deref(),
                    &server.host,
                );
                let raw_host = default_host.as_deref().unwrap_or(&server.host).trim();
                let host = raw_host.trim_end_matches('/');
                let host_has_own_path = crate::providers::types::webdav_host_has_own_path(host);
                let effective_base = if host_has_own_path { "" } else { base_path };
                // Some host strings already carry the scheme (`https://...`,
                // `webdavs://...`) because the GUI persists the full URL as
                // the host on certain WebDAV presets. In that case we MUST
                // NOT prepend another scheme or rclone refuses to dial, and
                // rclone only speaks lowercase http/https URLs.
                fn url_scheme(raw: &str) -> Option<(&'static str, &str)> {
                    let (scheme, rest) = raw.split_once("://")?;
                    if scheme.eq_ignore_ascii_case("http")
                        || scheme.eq_ignore_ascii_case("webdav")
                        || scheme.eq_ignore_ascii_case("dav")
                    {
                        Some(("http", rest))
                    } else if scheme.eq_ignore_ascii_case("https")
                        || scheme.eq_ignore_ascii_case("webdavs")
                        || scheme.eq_ignore_ascii_case("davs")
                    {
                        Some(("https", rest))
                    } else {
                        None
                    }
                }
                let url = if let Some((scheme, rest)) = url_scheme(host) {
                    // Same port rule as `WebDavConfig::opened_url`: a port in
                    // the URL's authority wins, else the port field when it
                    // is not the scheme default (or 443 on `http`).
                    let host = crate::util::endpoint::webdav_scheme_url(
                        scheme,
                        rest,
                        u16::try_from(server.port).ok(),
                    );
                    if effective_base.is_empty() && raw_host.ends_with('/') {
                        format!("{}/", host)
                    } else {
                        format!("{}{}", host, effective_base)
                    }
                } else {
                    let (bare, written) = crate::util::endpoint::read_server_field(host);
                    let port = written.map(u32::from).unwrap_or(server.port);
                    let scheme = webdav_export_scheme(&bare, port, options);
                    if webdav_is_local_bridge(&bare, port) {
                        notes.push_str(&format!(
                            "# '{}': local bridge on plain HTTP, its default; if TLS is on in the bridge app, make the url https:// (self-signed: add override.no_check_certificate = true)\n",
                            remote_name
                        ));
                    }
                    let host = profile_url(&bare, port, scheme);
                    format!("{host}{effective_base}")
                };
                // Resolve {username} template that Nextcloud-derived
                // presets store verbatim in the URL or initial path
                // (TAB.DIGITAL, FeliCloud).
                // `webdav_username_template_problem` refused an unfillable
                // template before this point; should one still fail here, the
                // profile is skipped with the reason, never written unresolved
                // and reported as exported.
                let url = match crate::connection_manifest::expand_username_in_url(
                    &url,
                    &server.username,
                ) {
                    Ok(url) => url,
                    Err(reason) => {
                        output.push_str(&format!(
                            "# skipped profile '{}': {}\n\n",
                            sanitized, reason
                        ));
                        outcome.skip(&server.name, &reason);
                        names.release(&remote_name);
                        continue;
                    }
                };
                // rclone's `nextcloud`/`owncloud` vendors do not auto-discover
                // the DAV collection root the way AeroFTP does at connect time
                // (PROPFIND probe -> `/remote.php/dav/files/<user>/`). They
                // require the full collection URL up front, otherwise the
                // exported remote cannot list or transfer. AeroFTP profiles
                // usually persist a bare host (empty basePath), so synthesise
                // the path here when it is missing. Generic WebDAV (vendor
                // `other`: Koofr, SharePoint, Fastmail) has no such convention
                // and is left untouched. Any explicit `/remote.php/` segment
                // already present is honoured verbatim.
                let url = if matches!(vendor, "nextcloud" | "owncloud")
                    && !url.contains("/remote.php/")
                {
                    format!(
                        "{}/remote.php/dav/files/{}/",
                        url.trim_end_matches('/'),
                        server.username
                    )
                } else {
                    url
                };
                body.push_str(&format!("url = {}\n", url));
                body.push_str(&format!("vendor = {}\n", vendor));
                // Puter signs in with an API token only: the account is in
                // the URL above, and the wire user is the literal `-token`.
                // Writing the account here made rclone answer 401.
                let wire_user = crate::providers::types::puter_export_wire_user(
                    server.provider_id.as_deref(),
                    &server.username,
                );
                body.push_str(&format!("user = {}\n", wire_user));
                if let Some(pw) = password {
                    body.push_str(&format!(
                        "pass = {}\n",
                        obscure_password(pw).unwrap_or_default()
                    ));
                }
                if profile_verify_cert_off(options) {
                    body.push_str(RCLONE_OVERRIDE_NO_CHECK_CERT);
                }
                webdav_url = Some(url);
            }
            "googledrive" => {
                body.push_str("type = drive\n");
                push_oauth_credentials(&mut body, &mut notes, &remote_name, options);
            }
            "dropbox" => {
                body.push_str("type = dropbox\n");
                push_oauth_credentials(&mut body, &mut notes, &remote_name, options);
            }
            "onedrive" => {
                body.push_str("type = onedrive\n");
                // rclone's `onedrive` backend needs `drive_id` + `drive_type`
                // (it fails at use with "unable to get drive_id and drive_type"),
                // even though the schema does not mark them Required. AeroFTP runs
                // on the `/me/drive` shortcut and captures both at connect time
                // into the vault; the bridge injects them into options here. If a
                // profile was never connected after this fix, they are absent and
                // the user must run `rclone config reconnect` / reconnect once in
                // AeroFTP to populate them. `region` is emitted when captured.
                if let Some(opts) = options {
                    if let Some(region) = opts
                        .get("region")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        body.push_str(&format!("region = {}\n", region));
                    }
                    if let Some(drive_id) = opts
                        .get("drive_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        body.push_str(&format!("drive_id = {}\n", drive_id));
                    }
                    if let Some(drive_type) = opts
                        .get("drive_type")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        body.push_str(&format!("drive_type = {}\n", drive_type));
                    }
                }
                push_oauth_credentials(&mut body, &mut notes, &remote_name, options);
            }
            "mega" => {
                body.push_str("type = mega\n");
                body.push_str(&format!("user = {}\n", server.username));
                if let Some(pw) = password {
                    body.push_str(&format!(
                        "pass = {}\n",
                        obscure_password(pw).unwrap_or_default()
                    ));
                }
            }
            "internxt" => {
                // rclone's `internxt` backend signs in with the account email
                // and password (`pass` is an `IsPassword` field, so obscured),
                // and also needs the decrypted `mnemonic`, which its own login
                // stores in the config. AeroFTP keeps the mnemonic in memory
                // only, so the remote is written without it and rclone derives
                // it on its own sign-in. Until then rclone refuses the remote
                // with "mnemonic is required" (rclone v1.75.1).
                body.push_str("type = internxt\n");
                body.push_str(&format!("email = {}\n", server.username));
                match password.filter(|pw| !pw.is_empty()) {
                    Some(pw) => {
                        body.push_str(&format!(
                            "pass = {}\n",
                            obscure_password(pw).unwrap_or_default()
                        ));
                        notes.push_str(&format!(
                            "# Internxt: run `rclone config reconnect {}` once before use.\n\
                             # rclone signs in with the email and password below and stores\n\
                             # the encryption mnemonic it needs, which AeroFTP does not keep\n\
                             # on disk.\n",
                            rclone_shell_arg(&remote_name, true)
                        ));
                    }
                    // Exported without credentials (the GUI "Include
                    // credentials" switch off). A reconnect would sign in with
                    // an empty password, since rclone does not ask for a
                    // missing one; `update --all` asks for it (not echoed) and
                    // then signs in (checked on rclone v1.75.1).
                    None => {
                        notes.push_str(&format!(
                            "# Internxt: no password was exported for this remote. Run\n\
                             # `rclone config update {} --all`: it asks for the password\n\
                             # without echoing it, then signs in and stores the encryption\n\
                             # mnemonic rclone needs.\n",
                            rclone_shell_arg(&remote_name, false)
                        ));
                    }
                }
                notes.push_str(
                    "# Internxt lets rclone sign in only on plans that include rclone\n\
                     # access: on other plans, the free one included, the sign-in stops\n\
                     # with 402 \"rclone access not allowed for this user tier\".\n",
                );
            }
            "proton" => {
                // Reached only by a native profile with a saved session:
                // `rclone_required_field_missing` turns the others away. The
                // four `client_*` lines are rclone's cached login, which it
                // uses before any password login. No password is written:
                // AeroFTP never holds the account password.
                body.push_str("type = protondrive\n");
                if !server.username.is_empty() {
                    body.push_str(&format!("username = {}\n", ini_value(&server.username)));
                }
                if let Some(lines) = proton_session_of(server) {
                    for (key, value) in lines {
                        body.push_str(&format!("{key} = {}\n", ini_value(&value)));
                    }
                }
                notes.push_str(
                    "# Proton Drive: this remote shares AeroFTP's session. Proton rotates\n\
                     # the refresh token, so the first of the two to refresh keeps it. Add\n\
                     # the account password with `rclone config` so rclone can sign in again\n\
                     # on its own.\n",
                );
            }
            "filen" => {
                // rclone's `filen` backend marks `email`, `password` AND
                // `api_key` all Required, and obtains the api_key only via the
                // Filen CLI `export-api-key` command: it does NOT derive it from
                // email + password. So a remote without an api_key is unusable
                // (it fails at first use with "failed to reveal api key: input
                // too short"). AeroFTP keeps the optional Filen CLI API key in
                // the vault under `filen_api_key_<id>` (issue #230); the export
                // path injects it into `options.filen_api_key`. When it is
                // present we emit a usable remote; when it is absent we emit a
                // commented scaffold telling the user to add the api_key rather
                // than a broken `type = filen` block.
                body.push_str("type = filen\n");
                body.push_str(&format!("email = {}\n", server.username));
                if let Some(pw) = password.filter(|p| !p.is_empty()) {
                    body.push_str(&format!(
                        "password = {}\n",
                        obscure_password(pw).unwrap_or_default()
                    ));
                }
                let api_key = options
                    .and_then(|o| o.get("filen_api_key"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(api_key) = api_key {
                    // The api_key is an rclone `IsPassword` field, so it is
                    // emitted obscured like `password`.
                    body.push_str(&format!(
                        "api_key = {}\n",
                        obscure_password(api_key).unwrap_or_default()
                    ));
                } else {
                    // No api_key available: rclone's filen backend Requires it
                    // and cannot derive it from the password, so the remote is
                    // incomplete. Emit a guidance comment (mirroring the OAuth
                    // "reconnect" path) instead of a silently broken remote.
                    notes.push_str(
                        "# api_key required but unavailable: rclone's filen backend\n\
                         # cannot derive it from your password. Get one with the Filen\n\
                         # CLI `export-api-key` command, obscure it (`rclone obscure`),\n\
                         # and add `api_key = <obscured>` to the section below, or set a\n\
                         # `Filen CLI API Key` on this profile in AeroFTP and re-export.\n",
                    );
                }
            }
            "box" => {
                body.push_str("type = box\n");
                push_oauth_credentials(&mut body, &mut notes, &remote_name, options);
            }
            "pcloud" => {
                body.push_str("type = pcloud\n");
                // rclone's pcloud `hostname` must be a real API host:
                // api.pcloud.com (US, the default) or eapi.pcloud.com (EU).
                // AeroFTP stores the region in options.region ("us"/"eu") or, on
                // OAuth profiles, only as a display label in `host`
                // ("pCloud (US)"/"pCloud (EU)"), never a hostname. Emitting that
                // label verbatim produced an unusable remote. Map it: emit the
                // EU host only for EU; omit for US (rclone defaults to it).
                let is_eu = options
                    .and_then(|o| o.get("region"))
                    .and_then(|v| v.as_str())
                    .map(|r| r.eq_ignore_ascii_case("eu"))
                    .unwrap_or_else(|| {
                        let h = server.host.to_ascii_lowercase();
                        h.contains("eu") || h.contains("eapi")
                    });
                if is_eu {
                    body.push_str("hostname = eapi.pcloud.com\n");
                }
                push_oauth_credentials(&mut body, &mut notes, &remote_name, options);
            }
            "azure" => {
                body.push_str("type = azureblob\n");
                body.push_str(&format!("account = {}\n", server.username));
                if let Some(pw) = password {
                    // Azure Blob `key` is the storage account access key
                    // (base64). rclone's azureblob backend does NOT mark
                    // this field as `IsPassword: true`, so it must be
                    // emitted plain (same reasoning as S3 secret_access_key).
                    body.push_str(&format!("key = {}\n", ini_value(pw)));
                }
                if let Some(opts) = options {
                    if let Some(container) = opts
                        .get("bucket")
                        .and_then(|v| v.as_str())
                        .filter(|c| c.trim() == *c)
                    {
                        // rclone's azureblob backend has no `container` key and
                        // ignores it; it stays for this importer, and the alias
                        // below is what rclone opens. One with an edge space
                        // cannot be held here: the alias carries it alone.
                        body.push_str(&format!("container = {}\n", container));
                    }
                }
                // Containers are addressed like S3 buckets (`remote:container`).
                // As written, like `s3_pinned_bucket`.
                if let Some(container) = options
                    .and_then(|o| o.get("bucket"))
                    .and_then(|v| v.as_str())
                    .filter(|c| !c.trim().is_empty())
                    .map(str::to_string)
                {
                    match write_bucket_alias(
                        &mut names,
                        &mut trailing,
                        &mut notes,
                        &remote_name,
                        &container,
                        "container",
                    ) {
                        Some(alias_name) => {
                            crypt_base = alias_name;
                            crypt_base_root = Some(container);
                        }
                        None => crypt_folder = Some(container),
                    }
                }
            }
            "swift" => {
                body.push_str("type = swift\n");
                body.push_str(&format!("user = {}\n", server.username));
                if let Some(pw) = password {
                    // Swift `key` is the API key / OS_PASSWORD. rclone's swift
                    // backend does NOT mark this field as `IsPassword: true`, so
                    // it is used verbatim and must be emitted plain (same
                    // reasoning as S3 secret_access_key and Azure key). Emitting
                    // an obscured value makes rclone send the obscured string as
                    // the password, which fails authentication.
                    body.push_str(&format!("key = {}\n", ini_value(pw)));
                }
                let blomp = swift_is_blomp(server);
                if let Some(auth) = swift_auth_url(server) {
                    // rclone would send the password there without a word.
                    if crate::profile_export::endpoint_needs_cleartext_consent(Some(&auth))
                        && !swift_export_cleartext_allowed(original_options)
                    {
                        let reason = "Swift sign-in over HTTP outside this machine requires explicit cleartext consent in the profile or an HTTPS address";
                        output.push_str(&format!("# skipped profile '{sanitized}': {reason}\n\n"));
                        outcome.skip(&server.name, reason);
                        names.release(&remote_name);
                        continue;
                    }
                    let versioned = swift_auth_url_has_version(&auth);
                    // AeroFTP finds the Keystone version by probing the auth
                    // root; rclone does not, and refuses an unversioned URL
                    // ("Can't find AuthVersion in AuthUrl"). Blomp is Keystone
                    // v2, so its root gets the version AeroFTP ends up dialing.
                    let auth = if blomp && !versioned {
                        format!("{}/v2.0", auth.trim_end_matches('/'))
                    } else {
                        auth
                    };
                    body.push_str(&format!("auth = {}\n", auth));
                    if !blomp && !versioned {
                        notes.push_str(&format!(
                            "# '{}': the auth URL names no Keystone version; set `auth_version` (1, 2 or 3) for rclone\n",
                            remote_name
                        ));
                    }
                }
                if profile_verify_cert_off(options) {
                    body.push_str(RCLONE_OVERRIDE_NO_CHECK_CERT);
                }
                let tenant = options
                    .and_then(|o| o.get("tenant"))
                    .and_then(|v| v.as_str())
                    .filter(|t| !t.trim().is_empty());
                // Blomp's Keystone v2 tenant is fixed (`auth_keystone_v2`).
                if let Some(tenant) = tenant.or(blomp.then_some("storage")) {
                    body.push_str(&format!("tenant = {}\n", tenant));
                }
                if let Some(opts) = options {
                    if let Some(region) = opts.get("region").and_then(|v| v.as_str()) {
                        body.push_str(&format!("region = {}\n", region));
                    }
                    if let Some(container) = opts
                        .get("bucket")
                        .and_then(|v| v.as_str())
                        .filter(|c| c.trim() == *c)
                    {
                        // rclone's swift backend has no `container` key either;
                        // one with an edge space is carried by the alias alone.
                        body.push_str(&format!("container = {}\n", container));
                    }
                }
                // Blomp lets no one list its containers (403 by design) and
                // gives each account one, named after the login, which AeroFTP
                // opens on its own (`discover_container`): that one is pinned.
                // Swift allows spaces in a container name, so the name is
                // kept as saved: trimmed, ` media` was exported as `media`.
                let container = options
                    .and_then(|o| o.get("bucket"))
                    .and_then(|v| v.as_str())
                    .filter(|c| !c.trim().is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        (blomp && !server.username.trim().is_empty())
                            .then(|| server.username.trim().to_string())
                    });
                if let Some(container) = container {
                    match write_bucket_alias(
                        &mut names,
                        &mut trailing,
                        &mut notes,
                        &remote_name,
                        &container,
                        "container",
                    ) {
                        Some(alias_name) => {
                            crypt_base = alias_name;
                            crypt_base_root = Some(container);
                        }
                        None => crypt_folder = Some(container),
                    }
                }
            }
            "yandexdisk" => {
                // rclone's backend type is `yandex` (not `yandexdisk`); the old
                // value produced a config rclone refused to load.
                body.push_str("type = yandex\n");
                push_oauth_credentials(&mut body, &mut notes, &remote_name, options);
            }
            "koofr" => {
                body.push_str("type = koofr\n");
                body.push_str(&format!("endpoint = https://{}\n", server.host));
                body.push_str(&format!("user = {}\n", server.username));
                if let Some(pw) = password {
                    body.push_str(&format!(
                        "password = {}\n",
                        obscure_password(pw).unwrap_or_default()
                    ));
                }
            }
            "jottacloud" => {
                body.push_str("type = jottacloud\n");
                // The password slot carries the Jotta OIDC refresh blob
                // (`{refresh_token, token_endpoint, username}`), the same shape
                // AeroFTP persists under `jottacloud_refresh_<id>`. rclone
                // accepts a token with only a refresh_token: it has no
                // access_token and a zero expiry, so rclone refreshes on first
                // use against the OIDC endpoint and authenticates without an
                // interactive re-login. Device and mountpoint are rediscovered
                // by rclone at runtime.
                if let Some(blob) = password {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(blob) {
                        let refresh = v
                            .get("refresh_token")
                            .and_then(|x| x.as_str())
                            .unwrap_or("");
                        let endpoint = v
                            .get("token_endpoint")
                            .and_then(|x| x.as_str())
                            .unwrap_or("");
                        let user = v
                            .get("username")
                            .and_then(|x| x.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&server.username);
                        if !user.is_empty() {
                            body.push_str(&format!("user = {}\n", ini_value(user)));
                        }
                        if !refresh.is_empty() {
                            // rclone's jottacloud backend expects a full
                            // oauth2.Token. A bare `{"refresh_token":...}` is
                            // reported as "no refresh token", and an EMPTY
                            // access_token makes rclone discard the token the
                            // same way. Emit a non-empty placeholder access
                            // token with an already-past expiry so rclone treats
                            // it as expired-but-refreshable and refreshes
                            // against the OIDC endpoint on first use.
                            let token = serde_json::json!({
                                "access_token": "expired",
                                "token_type": "Bearer",
                                "refresh_token": refresh,
                                "expiry": "2000-01-01T00:00:00Z",
                            });
                            body.push_str(&format!("token = {}\n", token));
                        }
                        if !endpoint.is_empty() {
                            body.push_str(&format!("token_endpoint = {}\n", ini_value(endpoint)));
                        }
                        // rclone refuses a jottacloud remote without a known
                        // config schema version ("outdated config - please
                        // reconfigure this backend"). Version 1 is the current
                        // schema for the standard auth flow.
                        body.push_str("configVersion = 1\n");
                    }
                }
            }
            "opendrive" => {
                body.push_str("type = opendrive\n");
                body.push_str(&format!("username = {}\n", server.username));
                if let Some(pw) = password {
                    body.push_str(&format!(
                        "password = {}\n",
                        obscure_password(pw).unwrap_or_default()
                    ));
                }
            }
            "zohoworkdrive" => {
                // rclone's backend type is `zoho`. Region uses TLD slugs
                // (`com` for US / Global, `com.au` for Australia). AeroFTP
                // stores `us` / `au` (and the other data-centre slugs that
                // match rclone already). Unmappable regions were skipped
                // before the section header; unwrap is then a mapped TLD.
                body.push_str("type = zoho\n");
                let region = options
                    .and_then(|o| o.get("region"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("us");
                let rclone_region =
                    zoho_region_to_rclone(region).expect("zohoworkdrive region preflighted");
                body.push_str(&format!("region = {}\n", ini_value(&rclone_region)));
                if let Some(folder) = options
                    .and_then(|o| o.get("root_folder_id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    body.push_str(&format!("root_folder_id = {}\n", ini_value(folder)));
                }
                push_oauth_credentials_inner(
                    &mut body,
                    &mut notes,
                    &remote_name,
                    options,
                    Some("Zoho-oauthtoken"),
                );
            }
            "backblaze" => {
                // AeroFTP's native Backblaze protocol maps to rclone's `b2`
                // backend: `account` (the key ID) + `key` (the application key).
                // `key` is NOT an rclone IsPassword field, so it is emitted plain
                // (same as S3 secret_access_key / Swift key). The bucket is part
                // of the remote path in rclone (`remote:bucket`), not a config
                // key, so a pinned one travels as an alias, like S3's.
                body.push_str("type = b2\n");
                body.push_str(&format!("account = {}\n", server.username));
                if let Some(pw) = password.filter(|p| !p.is_empty()) {
                    // F-01: strip CR/LF like the other plain-secret sinks
                    // (s3 secret_access_key, azure/swift key) so a crafted
                    // application key can't forge a second [section].
                    body.push_str(&format!("key = {}\n", ini_value(pw)));
                }
                // As written, like `s3_pinned_bucket`.
                if let Some(bucket) = options
                    .and_then(|o| o.get("bucket"))
                    .and_then(|v| v.as_str())
                    .filter(|b| !b.trim().is_empty())
                {
                    match write_bucket_alias(
                        &mut names,
                        &mut trailing,
                        &mut notes,
                        &remote_name,
                        bucket,
                        "bucket",
                    ) {
                        Some(alias_name) => {
                            crypt_base = alias_name;
                            crypt_base_root = Some(bucket.to_string());
                        }
                        None => crypt_folder = Some(bucket.to_string()),
                    }
                }
            }
            // Drime, Cloudinary and ImageKit take the same secrets AeroFTP
            // signs with. rclone v1.75.1 marks none of these fields
            // `IsPassword`, so they are written plain, CR/LF stripped like the
            // S3 and B2 keys; obscuring them would hand rclone a key it sends
            // as is and the service refuses. FileLu is not among them: see
            // `bridge_shared::bridge_export_refusal`.
            "drime" => {
                // The API token AeroFTP sends as a Bearer token. rclone reads
                // the default workspace when `workspace_id` is left out, the
                // same one AeroFTP addresses as `workspaceId=0`.
                body.push_str("type = drime\n");
                if let Some(pw) = password.filter(|p| !p.is_empty()) {
                    body.push_str(&format!("access_token = {}\n", ini_value(pw)));
                }
            }
            "kdrive" => {
                // The static API token preflighted above, written as
                // rclone's `token` blob with no expiry: valid without a
                // refresh (Go's zero time), so nothing is fabricated. The
                // remote stays rooted at the drive root; a start folder
                // travels as its own alias below.
                let credentials = kdrive_credentials
                    .as_ref()
                    .and_then(|credentials| credentials.as_ref().ok())
                    .expect("kdrive credentials validated");
                body.push_str("type = kdrive\n");
                body.push_str(&format!(
                    "drive_id = {}\n",
                    ini_value(&credentials.drive_id)
                ));
                body.push_str(&format!("root_folder_id = {}\n", KDRIVE_ROOT_FOLDER_ID));
                let token = serde_json::json!({
                    "access_token": credentials.token,
                    "token_type": "Bearer",
                });
                body.push_str(&format!("token = {}\n", ini_value(&token.to_string())));
            }
            "cloudinary" => {
                body.push_str("type = cloudinary\n");
                if let Some(cloud_name) = cloudinary_cloud_name(server) {
                    body.push_str(&format!("cloud_name = {}\n", cloud_name));
                }
                body.push_str(&format!("api_key = {}\n", server.username.trim()));
                if let Some(pw) = password.filter(|p| !p.is_empty()) {
                    body.push_str(&format!("api_secret = {}\n", ini_value(pw)));
                }
            }
            "dosya" => {
                // The dos_ key in clear (rclone reads `api_key` as written),
                // and the workspace when the profile names one; without it
                // rclone adopts the only workspace the key reaches, as
                // AeroFTP does.
                body.push_str("type = dosya\n");
                if let Some(pw) = password.filter(|p| !p.is_empty()) {
                    body.push_str(&format!("api_key = {}\n", ini_value(pw)));
                }
                if let Some(workspace) = dosya_workspace_option(options) {
                    body.push_str(&format!("workspace_id = {}\n", ini_value(&workspace)));
                }
            }
            "imagekit" => {
                body.push_str("type = imagekit\n");
                body.push_str(&format!(
                    "endpoint = {}\n",
                    imagekit_rclone_endpoint(&server.username)
                ));
                if let Some(public_key) = imagekit_public_key(options) {
                    body.push_str(&format!("public_key = {}\n", public_key));
                }
                if let Some(pw) = password.filter(|p| !p.is_empty()) {
                    body.push_str(&format!("private_key = {}\n", ini_value(pw)));
                }
            }
            // Protocols without rclone equivalent: skip
            _ => {
                // Nothing was written, so the name goes back: a profile that
                // produced no section must not push a later one to a suffix.
                names.release(&remote_name);
                outcome.skip(
                    &server.name,
                    &format!("protocol '{}' has no rclone backend", proto),
                );
                continue;
            }
        }

        // A path-rooted profile (sftp/ftp/webdav/kdrive/dosya) that starts in a
        // sub-folder: rclone has no "start here" key for these backends, so
        // the folder is carried as an `alias` remote, exactly like a pinned
        // S3 bucket. The alias name is generated, so it yields to every real
        // profile name; for kDrive and Dosya it opens under the drive or
        // workspace root.
        if matches!(
            proto,
            "sftp" | "ftp" | "ftps" | "webdav" | "kdrive" | "dosya"
        ) {
            // `/` is the root only for sftp, whose remote opens the login
            // folder; ftp and webdav remotes already open at `/`.
            if let Some(path) = options
                .and_then(|o| o.get("initial_path"))
                .and_then(|v| v.as_str())
                .filter(|p| !p.is_empty() && (*p != "/" || proto == "sftp"))
            {
                // sftp addresses an absolute folder as `remote:/abs`; ftp and
                // webdav paths are relative to the account/URL root.
                let alias_path = if proto == "sftp" {
                    // `~/docs` is under the login folder, which rclone's
                    // `nas:docs` opens (rclone takes `~` literally); `~` alone
                    // is the login folder the remote already opens.
                    match path.strip_prefix('~') {
                        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                            rest.trim_start_matches('/').to_string()
                        }
                        _ => path.to_string(),
                    }
                } else if let Some(url) = webdav_url.as_deref() {
                    webdav_alias_path(url, path, &server.username)
                } else {
                    path.trim_start_matches('/').to_string()
                };
                // rclone reads a config value without the spaces at its ends
                // (and a quoted one with its quotes), so `remote = nas:/data `
                // would open `/data`: a folder whose name ends in a space
                // cannot be written there, and the alias is left out. An empty
                // alias path is the collection the WebDAV URL already opens.
                if start_broken {
                    notes.push_str(&format!(
                        "# start-folder alias for '{}' omitted: its folder holds a line break, which rclone's config cannot hold\n",
                        server.name.replace(['\n', '\r'], " "),
                    ));
                    outcome.warn(
                        &server.name,
                        "start folder not exported: its folder holds a line break, which rclone's config cannot hold, so the remote opens at its root",
                    );
                    crypt_folder = Some(alias_path);
                } else if alias_path.is_empty() {
                    // sftp's `~`: the login folder the remote already opens,
                    // where a crypt scope is relative too.
                    if proto == "sftp" {
                        crypt_folder = Some(String::new());
                    }
                } else if alias_path.ends_with(char::is_whitespace) {
                    // Checked on the folder as filled: a user name with an edge
                    // space ends the folder in a space although the template
                    // ends in `}`.
                    let shown =
                        crate::connection_manifest::expand_username_in_path(path, &server.username)
                            .unwrap_or_else(|_| path.to_string());
                    notes.push_str(&format!(
                        "# start-folder alias for '{}' omitted: rclone's config cannot hold '{}', whose name ends in a space\n",
                        server.name.replace(['\n', '\r'], " "),
                        shown.replace(['\n', '\r'], " ")
                    ));
                    outcome.warn(
                        &server.name,
                        "start folder not exported: rclone's config cannot hold a folder whose name ends in a space, so the remote opens at its root",
                    );
                    crypt_folder = Some(alias_path);
                } else if proto == "kdrive" && !kdrive_names_survive_rclone_encoding(&alias_path) {
                    notes.push_str(&format!(
                        "# start-folder alias for '{}' omitted: rclone's kdrive encoding writes one of its folder names another way, so the alias would open another folder\n",
                        server.name.replace(['\n', '\r'], " "),
                    ));
                    outcome.warn(
                        &server.name,
                        "start folder not exported: rclone's kdrive encoding writes one of its folder names another way (a space at one end, '.', '..', a backslash, a name not in Unicode NFC, or a control or encoding character), so the remote opens at the drive root",
                    );
                    crypt_folder = Some(alias_path);
                } else if proto == "dosya" && !dosya_names_survive_rclone_encoding(&alias_path) {
                    notes.push_str(&format!(
                        "# start-folder alias for '{}' omitted: rclone's dosya encoding writes one of its folder names another way, so the alias would open another folder\n",
                        server.name.replace(['\n', '\r'], " "),
                    ));
                    outcome.warn(
                        &server.name,
                        "start folder not exported: rclone's dosya encoding writes one of its folder names another way (a space at one end, '.', '..', a backslash, or a quote, angle bracket, control or encoding character), so the remote opens at the workspace root",
                    );
                    crypt_folder = Some(alias_path);
                } else {
                    let desired = sanitize_rclone_remote_name(&format!("{remote_name}-path"));
                    match names.claim_generated(&desired) {
                        Some(alias_name) if !alias_name.is_empty() && alias_name != remote_name => {
                            if alias_name != desired {
                                trailing.push_str(&format!(
                                    "\n# renamed from '{}': that name is taken by another remote\n",
                                    desired
                                ));
                            }
                            trailing.push_str(&format!(
                            "\n# '{}' opens in '{}' in AeroFTP; address that folder as `{}:`.\n",
                            server.name.replace(['\n', '\r'], " "),
                            alias_path,
                            alias_name
                        ));
                            trailing.push_str(&format!("[{}]\n", alias_name));
                            trailing.push_str("type = alias\n");
                            trailing
                                .push_str(&format!("remote = {}:{}\n", remote_name, alias_path));
                            // A crypt overlay scoped by path must wrap the alias,
                            // so `rcloneCryptOverlayScope = /vault` resolves under
                            // the start folder, not under the account root. An
                            // imported `rcloneCryptRemote` is taken relative to
                            // this folder (`crypt_export_remote_target`).
                            crypt_base = alias_name;
                            crypt_base_root = Some(alias_path.to_string());
                            crypt_root_is_folder = true;
                        }
                        _ => {
                            notes.push_str(&format!(
                            "# start-folder alias for '{}' omitted: no free remote name near '{}'\n",
                            server.name.replace(['\n', '\r'], " "),
                            desired
                        ));
                            outcome.warn(
                                &server.name,
                                "start folder not exported: no free remote name for its alias, so the remote opens at its root",
                            );
                            crypt_folder = Some(alias_path);
                        }
                    }
                }
            }
        }

        // Rclone Crypt is a second remote wrapping this one. The overlay
        // path is always at or below the server's remote path, so
        // `remote = <base>:<path>` is derived rather than guessed. It is built
        // before this remote is written so that a refusal can be noted above
        // this remote's header, where it stays when rclone rewrites the file;
        // the names it claims come after this remote's in either order.
        // The app saves a WebDAV overlay scope as a path on the server, while
        // rclone's webdav remote, and the alias over it, start at the URL's
        // collection: the scope is taken in that form, or the collection
        // would be written twice (`dav-path:/remote.php/dav/files/alice/docs`).
        let scoped_crypt_options = match (proto, webdav_url.as_deref(), options) {
            ("webdav", Some(url), Some(o)) => o
                .get("rcloneCryptOverlayScope")
                .and_then(|v| v.as_str())
                .map(|scope| {
                    let mut o = o.clone();
                    o["rcloneCryptOverlayScope"] = serde_json::Value::String(format!(
                        "/{}",
                        webdav_alias_path(url, scope, &server.username)
                    ));
                    o
                }),
            // Under the login folder the app saves the scope as `~/projects`
            // (`resolveOverlayScope`; before, `/~/projects`, the `~` read as a
            // folder), while the alias holds `projects`: taken as written, the
            // crypt opened `/~/projects` inside the start folder. The scope is
            // taken from the login folder whatever the start folder is; where
            // it lies is settled below. An imported target comes first, as in
            // `crypt_export_remote_target`: `nas:docs` is under the login
            // folder too, and taken from the root it became `nas:/docs`, or
            // `nas-path:/docs` inside the start folder. `nas:/docs` stays
            // absolute and is written as imported.
            ("sftp", _, Some(o)) => {
                let imported = o
                    .get("rcloneCryptRemote")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|t| !t.is_empty());
                let from_login = match imported {
                    Some(target) => {
                        match sftp_start_folder(target.split_once(':').map_or(target, |(_, p)| p)) {
                            None => Some("/".to_string()),
                            Some(start) => sftp_login_relative_scope(&start),
                        }
                    }
                    None => o
                        .get("rcloneCryptOverlayScope")
                        .and_then(|v| v.as_str())
                        .and_then(sftp_login_relative_scope),
                };
                from_login.map(|scope| {
                    let mut o = o.clone();
                    if let Some(map) = o.as_object_mut() {
                        map.remove("rcloneCryptRemote");
                    }
                    o["rcloneCryptOverlayScope"] = serde_json::Value::String(scope);
                    o
                })
            }
            _ => None,
        };
        // A scope under the login folder that is not under the start folder's
        // alias (an absolute start folder such as `/` or `/srv`, none, or a
        // relative one it lies beside) wraps the clear remote, which opens the
        // login folder: `nas:vault`. Over the alias of `/` it was
        // `nas-path:/~/vault`, a folder named `~` at the root, where rclone
        // found none of the encrypted files and wrote new ones.
        if proto == "sftp" {
            let start = options
                .and_then(|o| o.get("initial_path"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // The start folder as a path from the login folder, when it is one.
            let start_from_login = if start.starts_with('~') {
                sftp_login_relative_scope(start)
            } else if start.trim().is_empty() || start.starts_with('/') {
                None
            } else {
                Some(format!("/{}", start.trim_matches('/')))
            };
            let scope_from_login = scoped_crypt_options
                .as_ref()
                .and_then(|o| o.get("rcloneCryptOverlayScope"))
                .and_then(|v| v.as_str());
            if let Some(scope) = scope_from_login {
                let under_start = start_from_login.as_deref().is_some_and(|root| {
                    root == "/" || scope == root || scope.starts_with(&format!("{root}/"))
                });
                if !under_start {
                    crypt_folder = Some(String::new());
                    crypt_base_root = None;
                }
            }
        }
        let mut crypt_section = String::new();
        let crypt_root = crypt_base_root.as_deref().map(|root| {
            if crypt_root_is_folder {
                AliasRoot::Folder(root)
            } else {
                AliasRoot::Bucket(root)
            }
        });
        let crypt_options = scoped_crypt_options.as_ref().or(options);
        // rclone's encoding of kDrive or Dosya names would wrap another folder
        // than the overlay's: the overlay is not written.
        type NamesSurvive = fn(&str) -> bool;
        let renamed_by_rclone: Option<(&str, NamesSurvive)> = match proto {
            "kdrive" => Some(("kDrive", kdrive_names_survive_rclone_encoding)),
            "dosya" => Some(("Dosya", dosya_names_survive_rclone_encoding)),
            _ => None,
        };
        let renamed_crypt_target = renamed_by_rclone.and_then(|(service, names_ok)| {
            crypt_options
                .filter(|o| o.get("rcloneCryptEnabled").and_then(|v| v.as_bool()) == Some(true))
                .map(|o| {
                    crypt_export_remote_target(
                        &crypt_base,
                        &remote_name,
                        crypt_root,
                        crypt_folder.as_deref(),
                        o,
                    )
                })
                .filter(|remote| !names_ok(remote.split_once(':').map_or("", |(_, p)| p)))
                .map(|remote| (service, remote))
        });
        let crypt_enabled = crypt_options
            .is_some_and(|o| o.get("rcloneCryptEnabled").and_then(|v| v.as_bool()) == Some(true));
        let crypt = match renamed_crypt_target {
            _ if crypt_enabled && crypt_broken => CryptSection::Refused(
                "its folder holds a line break, which rclone's config cannot hold, so it would wrap another folder"
                    .to_string(),
            ),
            Some((service, remote)) => CryptSection::Refused(format!(
                "it would wrap '{remote}', a {service} folder whose name rclone's {proto} encoding writes another way"
            )),
            None => append_crypt_remote_section(
                &mut crypt_section,
                &crypt_base,
                &remote_name,
                crypt_root,
                crypt_folder.as_deref(),
                crypt_options,
                &mut names,
            ),
        };
        if let CryptSection::Refused(reason) = &crypt {
            notes.push_str(&format!(
                "# crypt overlay for '{}' not written: {}\n",
                crypt_base, reason
            ));
        }

        // Header and body together, never one without the other.
        if remote_name != server.name {
            tracing::warn!(
                "[rclone export] profile '{}' exported as '{}' to satisfy rclone remote-name rules",
                server.name,
                remote_name
            );
            output.push_str(&format!(
                "# renamed from AeroFTP profile \"{}\" (rclone remote-name rules)\n",
                server.name.replace(['\n', '\r'], " ")
            ));
        }
        output.push_str(&notes);
        output.push_str(&format!("[{}]\n", remote_name));
        output.push_str(&body);
        output.push_str(&trailing);
        output.push('\n');
        outcome.profiles += 1;
        outcome.exported += 1 + trailing.matches("\ntype = alias\n").count();

        output.push_str(&crypt_section);
        match crypt {
            CryptSection::Written => outcome.exported += 1,
            CryptSection::None => {}
            CryptSection::Refused(reason) => outcome.skip(&server.name, &reason),
        }
    }

    // Atomic write + secure permissions, through the same helper the other
    // bridge exporters use: its temp file is O_EXCL/0600 (so a symlink planted
    // at a predictable sibling path cannot capture the secrets) and it unlinks
    // itself on any early return instead of leaving a partial cleartext file.
    crate::bridge_shared::write_export(outcome.exported, file_path, output.as_bytes())
        .map_err(|e| format!("Write rclone.conf: {}", e))?;

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The canonical secret-key list covers both spellings of the inline AWS
    /// STS token, so `options_without_secrets` strips `sessionToken` and
    /// `session_token` alike while non-secret options (region, endpoint)
    /// survive.
    #[test]
    fn options_without_secrets_strips_both_session_token_spellings() {
        assert!(crate::profile_export::OPTIONS_SECRET_KEYS.contains(&"sessionToken"));
        assert!(crate::profile_export::OPTIONS_SECRET_KEYS.contains(&"session_token"));
        let options = serde_json::json!({
            "region": "eu-west-1",
            "endpoint": "https://s3.example.com",
            "sessionToken": "CAMEL-SECRET",
            "session_token": "SNAKE-SECRET",
        });
        let stripped = options_without_secrets(Some(&options)).unwrap();
        assert_eq!(
            stripped,
            serde_json::json!({ "region": "eu-west-1", "endpoint": "https://s3.example.com" })
        );
        assert!(!stripped.to_string().contains("SECRET"));
    }

    /// Which OAuth app stays stored does not change from run to run.
    #[test]
    fn the_secrets_follow_the_order_of_the_servers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let remotes: String = (0..8)
            .map(|i| format!("[r{i}]\ntype = drive\nclient_id = app-{i}\nclient_secret = s\n\n"))
            .collect();
        std::fs::write(&path, remotes).unwrap();
        let result = import_rclone(&path).unwrap();
        let apps: Vec<_> = result
            .secrets_in_server_order()
            .into_iter()
            .map(|(_, secrets)| secrets.oauth_client_id.clone().unwrap())
            .collect();
        let expected: Vec<_> = (0..8).map(|i| format!("app-{i}")).collect();
        assert_eq!(apps, expected);

        // A token refreshes only with its own app: its remote chooses first.
        std::fs::write(
            &path,
            "[a]\ntype = drive\nclient_id = no-token\nclient_secret = s\n\n\
             [b]\ntype = drive\nclient_id = with-token\nclient_secret = s\n\
             token = {\"access_token\":\"x\",\"refresh_token\":\"y\"}\n",
        )
        .unwrap();
        let result = import_rclone(&path).unwrap();
        let first = result.secrets_in_server_order()[0].1;
        assert_eq!(first.oauth_client_id.as_deref(), Some("with-token"));
    }

    #[test]
    fn refreshable_tokens_precede_access_only_and_app_only_remotes_stably() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let remotes = [
            ("app-only", ""),
            ("access-only", r#"{"access_token":"a"}"#),
            (
                "empty-refresh",
                r#"{"access_token":"a","refresh_token":"  "}"#,
            ),
            (
                "refresh-first",
                r#"{"access_token":"a","refresh_token":"r"}"#,
            ),
            (
                "refresh-second",
                r#"{"access_token":"b","refresh_token":"s"}"#,
            ),
        ]
        .into_iter()
        .map(|(name, token)| {
            format!(
                "[{name}]\ntype = drive\nclient_id = {name}\nclient_secret = s\n{}\n",
                if token.is_empty() {
                    String::new()
                } else {
                    format!("token = {token}\n")
                }
            )
        })
        .collect::<String>();
        std::fs::write(&path, remotes).unwrap();
        let result = import_rclone(&path).unwrap();
        let apps: Vec<_> = result
            .secrets_in_server_order()
            .iter()
            .map(|(_, secret)| secret.oauth_client_id.as_deref().unwrap())
            .collect();
        assert_eq!(
            apps,
            [
                "refresh-first",
                "refresh-second",
                "access-only",
                "empty-refresh",
                "app-only"
            ]
        );
    }

    /// An app with no token yet is still kept: a later sign-in on this device needs it.
    #[test]
    fn an_oauth_remote_without_a_token_keeps_its_app() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "[app-only]\ntype = drive\nclient_id = my-app\nclient_secret = my-secret\n\n\
             [plain]\ntype = sftp\nhost = h.example.invalid\nuser = u\nclient_id = not-oauth\n",
        )
        .unwrap();
        let result = import_rclone(&path).unwrap();
        let id = result_app(&result, "app-only");
        let secrets = result.provider_secrets.get(&id).expect("the app");
        assert_eq!(secrets.oauth_client_id.as_deref(), Some("my-app"));
        assert_eq!(secrets.oauth_client_secret.as_deref(), Some("my-secret"));
        assert!(secrets.oauth.is_none());
        let plain = result_app(&result, "plain");
        assert!(!result.provider_secrets.contains_key(&plain));
    }

    fn result_app(result: &RcloneImportResult, name: &str) -> String {
        let server = result.servers.iter().find(|s| s.name == name).expect(name);
        server.id.clone()
    }

    #[test]
    fn swift_import_keeps_the_auth_url_consumed_by_the_provider() {
        let result = parse_rclone_conf(
            "[swift-test]\ntype = swift\nauth = http://127.0.0.1:8080/identity/v3/auth/tokens\nuser = synthetic\nkey = synthetic\n",
        );
        assert_eq!(result.len(), 1);
        let profile = map_remote(
            "swift-test",
            &result["swift-test"],
            None,
            ImportSourceKind::RcloneFile,
        )
        .unwrap();
        assert_eq!(
            profile.host,
            "http://127.0.0.1:8080/identity/v3/auth/tokens"
        );
        assert_eq!(profile.port, 8080);
    }

    /// Write `conf` to a uniquely-named temp file and return its path.
    fn tmp_write(conf: &str, name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, conf).expect("write temp conf");
        path
    }

    /// Minimal exportable profile, so the namespace tests read as the case
    /// they are about instead of as a wall of struct fields.
    fn export_server(
        name: &str,
        protocol: &str,
        options: Option<serde_json::Value>,
    ) -> RcloneExportServer {
        RcloneExportServer {
            id: name.to_string(),
            name: name.to_string(),
            host: "host.example".to_string(),
            port: 21,
            username: "user".to_string(),
            protocol: Some(protocol.to_string()),
            options,
            provider_id: None,
        }
    }

    fn export_to_string(
        servers: &[RcloneExportServer],
        tag: &str,
    ) -> (RcloneExportOutcome, String) {
        export_with_passwords(servers, &[], tag)
    }

    /// C-05. A crypt overlay names its section `<base>-crypt`, and nothing
    /// stopped that from being the name of a real profile. rclone does not
    /// reject a duplicate section: it merges the two key by key, last one
    /// wins, so the crypt remote the operator believed they exported is not
    /// there and `rclone sync` to that name writes in the clear. Reproduced on
    /// rclone 1.74.0.
    #[test]
    fn export_rclone_never_writes_one_section_name_twice() {
        let servers = vec![
            export_server(
                "minio",
                "ftp",
                Some(serde_json::json!({
                    "rcloneCryptEnabled": true,
                    "rcloneCryptPassword": "topsecret",
                })),
            ),
            export_server("minio-crypt", "ftp", None),
        ];
        let (outcome, conf) = export_to_string(&servers, "dup-names");

        assert_eq!(
            conf.matches("[minio-crypt]\n").count(),
            1,
            "exactly one section may carry a given name:\n{conf}"
        );
        // The real profile keeps the name it was given. The generated overlay
        // is the one that moves, because it is this exporter's invention.
        let crypt_at = conf
            .find("[minio-crypt-2]")
            .unwrap_or_else(|| panic!("the overlay must take a free name:\n{conf}"));
        assert!(
            conf[crypt_at..].starts_with("[minio-crypt-2]\ntype = crypt"),
            "the renamed section is the crypt one:\n{conf}"
        );
        assert!(
            conf.contains("[minio-crypt]\ntype = ftp"),
            "the real profile keeps its own name:\n{conf}"
        );
        assert_eq!(outcome.exported, 3, "base + overlay + second profile");
    }

    /// C-05, second half. A name the operator wrote by hand is not renamed
    /// behind their back: an `rclone sync vault:` they already have would
    /// silently start addressing something else.
    #[test]
    fn export_rclone_refuses_an_explicit_crypt_name_that_is_taken() {
        let servers = vec![
            export_server(
                "nas",
                "ftp",
                Some(serde_json::json!({
                    "rcloneCryptEnabled": true,
                    "rcloneCryptOverlayName": "vault",
                    "rcloneCryptPassword": "topsecret",
                })),
            ),
            export_server("vault", "ftp", None),
        ];
        let (outcome, conf) = export_to_string(&servers, "explicit-crypt");

        assert_eq!(conf.matches("[vault]\n").count(), 1, "one [vault]:\n{conf}");
        assert!(
            conf.contains("[vault]\ntype = ftp"),
            "[vault] is the real profile, not the overlay:\n{conf}"
        );
        assert!(
            !conf.contains("type = crypt"),
            "the overlay is refused, not renamed:\n{conf}"
        );
        assert!(
            !conf.contains("[vault-2]"),
            "an operator-chosen name is never suffixed:\n{conf}"
        );
        assert_eq!(outcome.exported, 2, "the two base remotes only");
        assert!(
            outcome.skipped.iter().any(|s| s.name == "nas"),
            "the refusal is reported, not silent: {:?}",
            outcome.skipped
        );
    }

    /// C-05, third half: the collision exists without crypt at all. The
    /// sanitizer maps every character outside rclone's set to `-` and collapses
    /// runs, so two different profile names can arrive at one remote name.
    #[test]
    fn export_rclone_separates_profiles_the_sanitizer_maps_together() {
        let servers = vec![
            export_server("nas(one)", "ftp", None),
            export_server("nas:one:", "ftp", None),
        ];
        let (outcome, conf) = export_to_string(&servers, "sanitizer-collision");

        assert_eq!(outcome.exported, 2, "both profiles are written:\n{conf}");
        assert_eq!(
            conf.matches("[nas-one]\n").count(),
            1,
            "the first keeps the sanitized name:\n{conf}"
        );
        assert!(
            conf.contains("[nas-one-2]"),
            "the second gets a free one:\n{conf}"
        );
    }

    /// C-05, fourth: a generated name must not take a real profile's name even
    /// when that profile is written later in the file.
    #[test]
    fn export_rclone_reserves_profile_names_before_generated_ones() {
        let servers = vec![
            export_server(
                "data",
                "s3",
                Some(serde_json::json!({ "bucket": "backup" })),
            ),
            export_server("data-backup", "ftp", None),
        ];
        let (_outcome, conf) = export_to_string(&servers, "reserved-first");

        assert_eq!(
            conf.matches("[data-backup]\n").count(),
            1,
            "one section with that name:\n{conf}"
        );
        assert!(
            conf.contains("[data-backup]\ntype = ftp"),
            "the real profile owns it even though the alias came first:\n{conf}"
        );
        assert!(
            conf.contains("[data-backup-2]\ntype = alias"),
            "the bucket alias steps aside:\n{conf}"
        );
    }

    /// C-13. rclone's zoho backend answers F6016 on every listing without the
    /// privatespace id. Discovery fills it in before the export, but returns
    /// silently on failed auth, on no network and on timeout, so a profile can
    /// reach the writer without one. Exporting it anyway reports a remote that
    /// lists nothing.
    #[test]
    fn export_rclone_skips_a_zoho_without_its_root_folder() {
        let servers = vec![export_server(
            "zoho",
            "zohoworkdrive",
            Some(serde_json::json!({ "region": "us" })),
        )];
        let (outcome, conf) = export_to_string(&servers, "zoho-no-root");

        assert_eq!(outcome.exported, 0, "nothing usable was written:\n{conf}");
        assert!(!conf.contains("type = zoho"), "no remote emitted:\n{conf}");
        assert_eq!(outcome.skipped.len(), 1, "{:?}", outcome.skipped);
        assert!(
            outcome.skipped[0].reason.contains("root_folder_id"),
            "the reason names what is missing: {:?}",
            outcome.skipped[0]
        );
    }

    #[test]
    fn export_rclone_keeps_a_zoho_that_has_its_root_folder() {
        let servers = vec![export_server(
            "zoho",
            "zohoworkdrive",
            Some(serde_json::json!({ "region": "us", "root_folder_id": "abc123" })),
        )];
        let (outcome, conf) = export_to_string(&servers, "zoho-with-root");

        assert_eq!(outcome.exported, 1, "{conf}");
        assert!(conf.contains("root_folder_id = abc123"), "{conf}");
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    }

    /// The cached login of an rclone `protondrive` remote, as rclone writes
    /// it: `client_salted_key_pass` is the base64 of the key password.
    const PROTON_REMOTE: &str = "[pd]\ntype = protondrive\nusername = someone@proton.me\n\
        password = NOT-A-REAL-OBSCURED-VALUE\nclient_uid = uid-1\n\
        client_access_token = access-1\nclient_refresh_token = refresh-1\n\
        client_salted_key_pass = a2V5LXBhc3N3b3JkLTE=\n";

    /// An rclone `protondrive` remote becomes a Proton Drive profile whose
    /// session (key password decoded) lands in the provider secrets, and the
    /// account password never comes along.
    #[test]
    fn a_protondrive_remote_imports_its_session_and_never_the_password() {
        let path = tmp_write(
            PROTON_REMOTE,
            &format!("aeroftp-test-proton-import-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();

        let server = result
            .servers
            .iter()
            .find(|s| s.name == "pd")
            .expect("imported");
        assert_eq!(server.protocol.as_deref(), Some("proton"));
        assert_eq!(server.username, "someone@proton.me");
        assert!(
            server.credential.is_none(),
            "the account password stays out"
        );
        let mode = server
            .options
            .as_ref()
            .and_then(|o| o.get("proton_mode"))
            .cloned();
        assert_eq!(mode, Some(serde_json::json!(imported_proton_mode())));

        let secrets = result.provider_secrets.get(&server.id);
        if cfg!(feature = "proton-native") {
            let session: serde_json::Value = serde_json::from_str(
                secrets
                    .and_then(|s| s.proton_native_session.as_deref())
                    .expect("session imported"),
            )
            .unwrap();
            assert_eq!(
                session,
                serde_json::json!({
                    "uid": "uid-1",
                    "access_token": "access-1",
                    "refresh_token": "refresh-1",
                    "key_password": "key-password-1",
                })
            );
        } else {
            assert!(secrets
                .and_then(|s| s.proton_native_session.as_ref())
                .is_none());
        }
        // The native import's note comes from the writer, once the session is
        // stored; the CLI-only build says why the session was left out.
        if cfg!(feature = "proton-native") && imported_proton_mode() == "native" {
            let reasons: Vec<&str> = result
                .warnings
                .iter()
                .map(|warning| warning.reason.as_str())
                .collect();
            assert!(reasons.is_empty(), "{reasons:?}");
        } else {
            assert_eq!(result.warnings.len(), 1, "the left-out session is reported");
        }
        // A Rust line continuation lost in an edit once left 18 spaces inside.
        for text in result
            .warnings
            .iter()
            .map(|warning| warning.reason.as_str())
            .chain([RCLONE_SESSION_SHARED, TEMPLATE_SESSION_SHARED])
        {
            assert!(!text.contains("  "), "{text:?}");
        }
    }

    #[test]
    fn a_protondrive_remote_without_a_complete_session_asks_for_a_sign_in() {
        let partial = PROTON_REMOTE.replace("client_refresh_token = refresh-1\n", "");
        let path = tmp_write(
            &partial,
            &format!("aeroftp-test-proton-partial-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let server = result
            .servers
            .iter()
            .find(|s| s.name == "pd")
            .expect("imported");
        assert!(!result.provider_secrets.contains_key(&server.id));
        assert!(
            result.warnings[0].reason.contains("sign in"),
            "{}",
            result.warnings[0].reason
        );
    }

    /// A native profile exports as rclone's cached login, and that file
    /// imports back to the very same session.
    #[test]
    fn a_native_proton_profile_round_trips_through_rclone() {
        let session = r#"{"uid":"uid-1","access_token":"access-1","refresh_token":"refresh-1","key_password":"key-password-1"}"#;
        let mut server = export_server(
            "pd",
            "proton",
            Some(serde_json::json!({
                "proton_mode": "native",
                PROTON_SESSION_OPTION: session,
            })),
        );
        server.username = "someone@proton.me".into();
        let (outcome, conf) = export_to_string(&[server], "proton-native");
        assert_eq!(outcome.exported, 1, "{conf}");
        for line in [
            "type = protondrive",
            "username = someone@proton.me",
            "client_uid = uid-1",
            "client_access_token = access-1",
            "client_refresh_token = refresh-1",
            "client_salted_key_pass = a2V5LXBhc3N3b3JkLTE=",
        ] {
            assert!(conf.contains(line), "missing {line:?} in\n{conf}");
        }
        assert!(
            !conf.contains("password ="),
            "no password is written:\n{conf}"
        );

        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-proton-roundtrip-{}.conf", std::process::id()),
        );
        let back = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        if cfg!(feature = "proton-native") {
            let id = &back.servers[0].id;
            let imported = back.provider_secrets[id]
                .proton_native_session
                .clone()
                .expect("session back");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&imported).unwrap(),
                serde_json::from_str::<serde_json::Value>(session).unwrap()
            );
        }
    }

    #[test]
    fn a_cli_or_signed_out_proton_profile_is_skipped_with_its_reason() {
        let cli = export_server("cli", "proton", None);
        let signed_out = export_server(
            "out",
            "proton",
            Some(serde_json::json!({ "proton_mode": "native" })),
        );
        let (outcome, conf) = export_to_string(&[cli, signed_out], "proton-skipped");
        assert_eq!(outcome.exported, 0, "{conf}");
        assert!(!conf.contains("type = protondrive"), "{conf}");
        let reason = |name: &str| {
            outcome
                .skipped
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.reason.clone())
                .unwrap_or_default()
        };
        assert!(
            reason("cli").contains("Proton's own CLI"),
            "{}",
            reason("cli")
        );
        assert!(reason("out").contains("not signed in"), "{}", reason("out"));
    }

    /// The JSON the importer writes is the native client's `StoredSession`.
    #[cfg(feature = "proton-native")]
    #[test]
    fn the_imported_session_is_what_the_native_client_reads() {
        let mut remote = RcloneRemote::new();
        for (key, value) in [
            ("client_uid", "uid-1"),
            ("client_access_token", "access-1"),
            ("client_refresh_token", "refresh-1"),
            ("client_salted_key_pass", "a2V5LXBhc3N3b3JkLTE="),
        ] {
            remote.insert(key.to_string(), value.to_string());
        }
        let json = rclone_proton_session_to_aeroftp(&remote).expect("complete");
        let stored: crate::providers::proton_native::session::StoredSession =
            serde_json::from_str(&json).expect("a StoredSession");
        assert_eq!(stored.key_password, "key-password-1");
        assert_eq!(stored.refresh_token.as_deref(), Some("refresh-1"));
    }

    /// L-10. An export where everything is refused used to be indistinguishable
    /// from a successful one: `Ok(0)` and a success envelope, while the
    /// adjacent "nothing selected" case exits 4.
    #[test]
    fn export_rclone_reports_what_it_left_out_when_it_wrote_nothing() {
        let servers = vec![export_server(
            "zoho-ca",
            "zohoworkdrive",
            Some(serde_json::json!({ "region": "ca", "root_folder_id": "abc123" })),
        )];
        let (outcome, _conf) = export_to_string(&servers, "zoho-region");

        assert_eq!(outcome.exported, 0);
        assert_eq!(outcome.skipped.len(), 1, "{:?}", outcome.skipped);
        assert_eq!(outcome.skipped[0].name, "zoho-ca");
        assert!(
            outcome.skipped[0].reason.contains("region"),
            "{:?}",
            outcome.skipped[0]
        );
    }

    /// L-11. The `[name]` header used to be written before the match that
    /// decides whether the protocol has an rclone backend, so the fall-through
    /// arm would have left a section with no `type =`, which rclone loads as a
    /// remote with no backend. Unreachable today only because both callers
    /// pre-filter, in a different file: this walks that gate and holds the
    /// writer to it, so the two cannot drift apart in silence.
    #[test]
    fn every_gated_protocol_writes_a_section_with_a_backend() {
        for proto in crate::bridge_shared::bridge_supported_protocols("rclone") {
            // Zoho needs both, Cloudinary its cloud name, ImageKit its
            // public key and Proton Drive a native session, or they are
            // skipped for the reasons above.
            let options = match *proto {
                "proton" => Some(serde_json::json!({
                    "proton_mode": "native",
                    PROTON_SESSION_OPTION: r#"{"uid":"u","access_token":"a","refresh_token":"r","key_password":"k"}"#,
                })),
                "zohoworkdrive" => {
                    Some(serde_json::json!({ "region": "us", "root_folder_id": "abc123" }))
                }
                "cloudinary" => Some(serde_json::json!({ "bucket": "demo-cloud" })),
                "imagekit" => Some(serde_json::json!({ "imagekit_public_key": "public_x" })),
                "kdrive" => Some(serde_json::json!({ "drive_id": "12345" })),
                _ => None,
            };
            let servers = vec![export_server("remote", proto, options)];
            // kDrive's vault secret is its static API token, which the
            // no-password helper cannot supply.
            let (outcome, conf) = if *proto == "kdrive" {
                export_with_passwords(
                    &servers,
                    &[("remote", "synthetic-kdrive-token")],
                    &format!("gate-{proto}"),
                )
            } else {
                export_to_string(&servers, &format!("gate-{proto}"))
            };

            assert_eq!(
                outcome.exported, 1,
                "protocol '{proto}' is exportable per the gate but wrote nothing:\n{conf}"
            );
            let section = conf
                .find("[remote]\n")
                .unwrap_or_else(|| panic!("protocol '{proto}' wrote no section:\n{conf}"));
            assert!(
                conf[section..].starts_with("[remote]\ntype = "),
                "protocol '{proto}' wrote a section with no backend:\n{conf}"
            );
        }
    }

    /// L-11, the other direction: a protocol the writer has no arm for must
    /// leave nothing behind at all, not a header waiting for a `type =`.
    #[test]
    fn a_protocol_without_an_rclone_backend_writes_no_section() {
        let servers = vec![
            export_server("peer-drive", "peer", None),
            export_server("peer-drive", "ftp", None),
        ];
        let (outcome, conf) = export_to_string(&servers, "no-backend");

        assert_eq!(outcome.exported, 1, "only the ftp profile:\n{conf}");
        assert_eq!(
            conf.matches("[peer-drive]\n").count(),
            1,
            "no orphan header, and the name is free for the ftp profile:\n{conf}"
        );
        assert!(
            conf.contains("[peer-drive]\ntype = ftp"),
            "the released name went to the profile that could use it:\n{conf}"
        );
        assert!(
            outcome.skipped.iter().any(|s| s.reason.contains("peer")),
            "{:?}",
            outcome.skipped
        );
    }

    /// CLAUDE-AV-B9-02: an uncapped parse let a single 10 MB config declare
    /// hundreds of thousands of remotes, each costing a whole-vault rewrite.
    #[test]
    fn parse_rclone_conf_stops_at_the_remote_cap() {
        let mut conf = String::new();
        for i in 0..(MAX_REMOTES + 500) {
            conf.push_str(&format!("[r{i}]\ntype = ftp\nhost = h\n"));
        }
        let result = import_text(&conf, "remote-cap-production");
        assert_eq!(result.total_remotes, MAX_REMOTES);
        assert_eq!(result.servers.len(), MAX_REMOTES);
        assert_eq!(result.servers[0].host, "h");
    }

    /// The cap must not disturb an ordinary config.
    #[test]
    fn parse_rclone_conf_keeps_every_remote_below_the_cap() {
        let conf = "[a]\ntype = ftp\nhost = h1\n\n[b]\ntype = sftp\nhost = h2\n";
        let result = import_text(conf, "below-cap-production");
        assert_eq!(result.total_remotes, 2);
        assert_eq!(result.servers.len(), 2);
        assert_eq!(imported(&result, "b").host, "h2");
    }

    #[test]
    fn test_parse_ini() {
        let conf = r#"
[mynas]
type = sftp
host = 192.168.1.100
port = 22
user = admin
pass = some_obscured_value

[backup-s3]
type = s3
provider = AWS
access_key_id = AKIAIOSFODNN7EXAMPLE
secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY
region = eu-west-1
"#;
        let sections = parse_rclone_conf(conf);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections["mynas"]["type"], "sftp");
        assert_eq!(sections["mynas"]["host"], "192.168.1.100");
        assert_eq!(sections["backup-s3"]["provider"], "AWS");
    }

    #[test]
    fn test_parse_webdav_url() {
        let (host, path, port) =
            parse_webdav_url("https://cloud.example.com/remote.php/dav/files/user/");
        assert_eq!(host, "cloud.example.com");
        assert_eq!(path, "/remote.php/dav/files/user/");
        assert_eq!(port, 443);

        let (host, path, port) = parse_webdav_url("http://localhost:8080/webdav");
        assert_eq!(host, "localhost");
        assert_eq!(path, "/webdav");
        assert_eq!(port, 8080);
    }

    #[test]
    fn test_parse_webdav_url_parts_decodes_userinfo_preserving_invalid_escapes() {
        let parts = parse_webdav_url_parts("https://alice%40corp:p%40ss@dav.example.test/dav/");
        assert_eq!(parts.userinfo_user.as_deref(), Some("alice@corp"));
        assert_eq!(parts.userinfo_pass.as_deref(), Some("p@ss"));
        assert_eq!(parts.host, "dav.example.test");
        assert_eq!(parts.base_path, "/dav/");
        assert_eq!(parts.sanitized_url, "https://dav.example.test/dav/");

        let invalid = parse_webdav_url_parts(
            "https://bad%ZZusr%C3%A9:p%20%FF%40s+1%@dav.example.test/files/",
        );
        assert_eq!(invalid.userinfo_user.as_deref(), Some("bad%ZZusré"));
        assert_eq!(invalid.userinfo_pass.as_deref(), Some("p %FF@s+1%"));
        assert_eq!(invalid.host, "dav.example.test");
    }

    #[test]
    fn test_map_remote_refuses_userinfo_in_host_bearing_keys() {
        for (rtype, key, val) in [
            ("ftp", "host", "ftp://alice:SuperSecret!@ftp.example.test"),
            ("sftp", "host", "bob:SuperSecret!@sftp.example.test"),
            (
                "s3",
                "endpoint",
                "https://AKIA:SuperSecret!@s3.example.test",
            ),
            (
                "swift",
                "auth",
                "https://user:SuperSecret!@auth.example.test/v3",
            ),
        ] {
            let mut remote = HashMap::new();
            remote.insert("type".into(), rtype.into());
            remote.insert(key.into(), val.into());
            let err = map_remote("bad", &remote, None, ImportSourceKind::Template)
                .err()
                .expect("host-bearing key with userinfo must be refused");
            assert!(!err.contains("SuperSecret"), "err leaked secret: {err}");
            assert!(err.contains(key), "err should name key {key}: {err}");
        }

        let mut s3_path_at = HashMap::new();
        s3_path_at.insert("type".into(), "s3".into());
        s3_path_at.insert("provider".into(), "Other".into());
        s3_path_at.insert("endpoint".into(), "https://s3.example.test/@public".into());
        assert!(
            map_remote("ok", &s3_path_at, None, ImportSourceKind::Template).is_ok(),
            "@ in URL path after host must still be accepted"
        );
    }

    #[test]
    fn ftp_and_sftp_proxy_options_are_warned_without_copying_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let proxy_user = "proxy-user";
        let proxy_secret = "proxy-secret";
        std::fs::write(
            &path,
            format!(
                "[ftp-proxy]\ntype = ftp\nhost = ftp.example.com\nuser = user\nsocks_proxy = {proxy_user}:{proxy_secret}@localhost:9005\n\
                 [sftp-proxy]\ntype = sftp\nhost = sftp.example.com\nuser = user\nhttp_proxy = http://{proxy_user}:{proxy_secret}@proxy.example.com:8080\n\
                 [direct]\ntype = sftp\nhost = direct.example.com\nuser = user\n"
            ),
        )
        .unwrap();

        let result = import_rclone(&path).unwrap();
        assert_eq!(result.servers.len(), 3);
        assert_eq!(result.warnings.len(), 2);
        assert!(result.warnings.iter().any(|warning| {
            warning.name == "ftp-proxy"
                && warning.reason.contains("SOCKS5")
                && warning.reason.contains("rclone uses")
        }));
        assert!(result.warnings.iter().any(|warning| {
            warning.name == "sftp-proxy" && warning.reason.contains("HTTP CONNECT")
        }));
        let serialized = serde_json::to_string(&result.warnings).unwrap();
        assert!(!serialized.contains(proxy_secret));
        assert!(!serialized.contains(proxy_user));
    }

    #[test]
    fn inherited_dotted_section_proxies_warn_unless_explicitly_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "\
[base]
type = sftp
host = base.example.com
user = user
socks_proxy = localhost:9005

[base.child]
type = sftp
host = child.example.com
user = user

[base.child.grand]
type = ftp
host = grand.example.com
user = user

[base.cleared]
type = sftp
host = cleared.example.com
user = user
socks_proxy =

[base.orphan.leaf]
type = sftp
host = leaf.example.com
user = user

[child-alias]
type = alias
remote = base.child:sub

[hbase]
type = sftp
host = hbase.example.com
user = user
http_proxy = http://proxy.example.com:8080

[hbase.child]
type = sftp
host = hchild.example.com
user = user

[hbase.cleared]
type = sftp
host = hcleared.example.com
user = user
http_proxy =
",
        )
        .unwrap();

        let result = import_rclone(&path).unwrap();
        assert_eq!(
            result.servers.len(),
            9,
            "skipped: {:?}",
            result.skipped.len()
        );
        let socks_warned: Vec<&str> = result
            .warnings
            .iter()
            .filter(|w| w.reason.contains("SOCKS5"))
            .map(|w| w.name.as_str())
            .collect();
        for expected in ["base", "base.child", "base.child.grand", "child-alias"] {
            assert!(
                socks_warned.contains(&expected),
                "expected SOCKS5 warning for {expected}, got {socks_warned:?}"
            );
        }
        for unexpected in ["base.cleared", "base.orphan.leaf"] {
            assert!(
                !socks_warned.contains(&unexpected),
                "did not expect SOCKS5 warning for {unexpected}, got {socks_warned:?}"
            );
        }

        let http_warned: Vec<&str> = result
            .warnings
            .iter()
            .filter(|w| w.reason.contains("HTTP CONNECT"))
            .map(|w| w.name.as_str())
            .collect();
        for expected in ["hbase", "hbase.child"] {
            assert!(
                http_warned.contains(&expected),
                "expected HTTP CONNECT warning for {expected}, got {http_warned:?}"
            );
        }
        assert!(
            !http_warned.contains(&"hbase.cleared"),
            "did not expect HTTP CONNECT warning for hbase.cleared, got {http_warned:?}"
        );
    }

    #[test]
    fn external_ssh_sftp_remotes_are_skipped_without_echoing_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            concat!(
                "[jumped]\ntype = sftp\nhost = old.example.test\nuser = u\nsocks_proxy = localhost:9005\nssh = ssh -J bastion.example.com -i /home/u/.ssh/jump_key alice@files.example.test\n",
                "[jumped.child]\ntype = sftp\nhost = 10.0.0.6\nuser = u\n",
                "[jumped.direct]\ntype = sftp\nhost = 10.0.0.7\nuser = u\nssh =\nsocks_proxy =\n",
                "[direct-only]\ntype = sftp\nhost = direct.example.test\nuser = u\n",
            ),
        )
        .unwrap();

        let result = import_rclone(&path).unwrap();
        let server_names: Vec<&str> = result.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(server_names, vec!["direct-only", "jumped.direct"]);
        assert!(
            result.warnings.is_empty(),
            "skipped ssh remotes must not emit proxy warnings: {:?}",
            result
                .warnings
                .iter()
                .map(|w| (&w.name, &w.reason))
                .collect::<Vec<_>>()
        );
        let skipped_names: Vec<&str> = result.skipped.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(skipped_names, vec!["jumped", "jumped.child"]);
        for skip in &result.skipped {
            assert!(skip.reason.contains("`ssh`"), "{}", skip.reason);
            assert!(skip.reason.contains("manually"), "{}", skip.reason);
            assert!(!skip.reason.contains("bastion"));
            assert!(!skip.reason.contains("jump_key"));
            assert!(!skip.reason.contains("files.example.test"));
        }
    }

    #[test]
    fn credential_bearing_backend_type_is_sanitized_in_skip_report() {
        let result = import_text(
            "[odd]\ntype = ftp://alice:pw@host?token=x\n",
            "credential-bearing-backend-type",
        );

        assert!(result.servers.is_empty());
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.skipped[0].rclone_type, "host");
        assert!(result.skipped[0].reason.contains("host"));
        let serialized = serde_json::to_string(&result.skipped).unwrap();
        for secret in ["alice", "pw", "token=x"] {
            assert!(!serialized.contains(secret), "{serialized}");
        }
    }

    #[test]
    fn nested_alias_error_sanitizes_connection_string_name() {
        let secret = "ALIAS_CONNECTION_STRING_SECRET";
        let name = format!("store,secret_access_key={secret}");
        let sections = HashMap::from([(
            name.clone(),
            RcloneRemote::from([
                ("type".to_string(), "alias".to_string()),
                ("remote".to_string(), String::new()),
            ]),
        )]);

        let error = resolve_alias_target(&format!("{name}:"), &sections).unwrap_err();
        assert!(error.contains("rclone remote"));
        assert!(!error.contains(secret), "{error}");
    }

    #[test]
    fn connection_string_names_are_redacted_in_file_and_template_reports() {
        let secret = "CONNECTION_STRING_SENTINEL";
        let name = format!("store,secret_access_key={secret}:bucket");
        let config = format!(
            "\n# source offset\n[{name}]\ntype = sftp\nhost = files.example.test\nuser = alice\nssh = ssh files.example.test\n"
        );
        let imported = import_text(&config, "connection-string-name");
        assert_eq!(imported.skipped.len(), 1);
        assert_eq!(imported.skipped[0].name, "rclone remote");

        let evaluated = evaluate_template_text(
            &config,
            None,
            "test-paste",
            &TemplateSecretPolicy::default(),
        )
        .unwrap();
        assert_eq!(evaluated.skipped.len(), 1);
        assert_eq!(evaluated.skipped[0].name, "rclone remote");
        assert_eq!(evaluated.skipped[0].start_line, 3);
        let serialized = serde_json::to_string(&(
            &imported.skipped,
            &imported.warnings,
            &evaluated.skipped,
            &evaluated.warnings,
        ))
        .unwrap();
        assert!(!serialized.contains(secret), "{serialized}");

        let profile_secret = "TEMPLATE_PROFILE_NAME_SENTINEL";
        let profile_name =
            format!("sftp://alice:{profile_secret}@sftp.example.test?token={profile_secret}");
        let profile_config = format!(
            "\n# source offset\n[{profile_name}]\ntype = sftp\nhost = sftp.example.test\nuser = alice\nsocks_proxy = localhost:9005\n"
        );
        let preview = crate::template_import::preview_template_with_current(
            &crate::template_import::TemplateInput::Text {
                content: profile_config,
            },
            &crate::template_import::TemplatePreviewOptions::default(),
            &[],
        )
        .unwrap();
        assert_eq!(preview.rows.len(), 1);
        assert_eq!(preview.rows[0].block_name, "sftp.example.test");
        assert_eq!(preview.rows[0].target_name, "sftp.example.test");
        assert_eq!(preview.rows[0].start_line, 3);
        let preview_json = serde_json::to_string(&preview).unwrap();
        assert!(!preview_json.contains(profile_secret), "{preview_json}");
    }

    #[test]
    fn rclone_proxy_precedence_reports_socks5_only_when_both_proxies_are_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            concat!(
                "[both]\ntype = ftp\nhost = ftp.example.com\nuser = u\nsocks_proxy = localhost:9005\nhttp_proxy = http://proxy.example.com:8080\n",
                "[http-only]\ntype = sftp\nhost = sftp.example.com\nuser = u\nhttp_proxy = http://proxy.example.com:8080\n",
            ),
        )
        .unwrap();

        let result = import_rclone(&path).unwrap();
        assert_eq!(result.servers.len(), 2);
        let both: Vec<_> = result
            .warnings
            .iter()
            .filter(|w| w.name == "both")
            .collect();
        assert_eq!(
            both.len(),
            1,
            "SOCKS5 must take precedence over HTTP CONNECT"
        );
        assert!(both[0].reason.contains("SOCKS5"));
        assert!(!both[0].reason.contains("HTTP CONNECT"));

        let http_only: Vec<_> = result
            .warnings
            .iter()
            .filter(|w| w.name == "http-only")
            .collect();
        assert_eq!(http_only.len(), 1);
        assert!(http_only[0].reason.contains("HTTP CONNECT"));
    }

    #[test]
    fn rclone_goconfig_substitutions_resolve_before_proxy_checks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let secret_proxy = "127.0.0.1:9994";
        std::fs::write(
            &path,
            format!(
                "[DEFAULT]\ndef_proxy = {secret_proxy}\ntransport_cmd = ssh alice@files.example.test\n\n\
                 [unset-subst]\ntype = sftp\nhost = a.example.com\nuser = u\nsocks_proxy = %(unset)s\n\n\
                 [default-subst]\ntype = sftp\nhost = b.example.com\nuser = u\nsocks_proxy = %(def_proxy)s\n\n\
                 [collide-empty-local-proxy]\ntype = sftp\nhost = c1.example.com\nuser = u\ndef_proxy =\nsocks_proxy = %(def_proxy)s\n\n\
                 [collide-empty-local-ssh]\ntype = sftp\nhost = old.example.test\nuser = u\ntransport_cmd =\nssh = %(transport_cmd)s\n\n\
                 [parent]\ntype = sftp\nhost = c.example.com\nuser = u\nmy_proxy = {secret_proxy}\nsocks_proxy = %(my_proxy)s\n\n\
                 [parent.child]\ntype = sftp\nhost = d.example.com\nuser = u\n"
            ),
        )
        .unwrap();

        let result = import_rclone(&path).unwrap();
        let socks_warned: Vec<&str> = result
            .warnings
            .iter()
            .filter(|w| w.reason.contains("SOCKS5"))
            .map(|w| w.name.as_str())
            .collect();
        assert!(
            !socks_warned.contains(&"unset-subst"),
            "unset %(var)s resolves to empty in rclone: {socks_warned:?}"
        );
        for expected in [
            "default-subst",
            "collide-empty-local-proxy",
            "parent",
            "parent.child",
        ] {
            assert!(
                socks_warned.contains(&expected),
                "expected SOCKS5 warning for {expected}: {socks_warned:?}"
            );
        }
        assert!(
            !result
                .servers
                .iter()
                .any(|s| s.name == "collide-empty-local-ssh"),
            "[DEFAULT] transport_cmd must beat empty local transport_cmd and skip the SFTP remote"
        );
        assert!(
            result
                .skipped
                .iter()
                .any(|s| s.name == "collide-empty-local-ssh" && s.reason.contains("`ssh`")),
            "expected external ssh skip for collide-empty-local-ssh"
        );
        let serialized_warnings = serde_json::to_string(&result.warnings).unwrap();
        let serialized_skipped = serde_json::to_string(&result.skipped).unwrap();
        assert!(!serialized_warnings.contains(secret_proxy));
        assert!(!serialized_skipped.contains("files.example.test"));
    }

    #[test]
    fn rclone_oversized_and_cyclic_substitutions_skip_remote_without_leaking_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let long_cmd = format!(
            "ssh -J secret-jump-host.invalid {} alice@target.invalid",
            "x".repeat(4200)
        );
        std::fs::write(
            &path,
            format!(
                "[oversized-ssh]\ntype = sftp\nhost = old.example.test\nuser = u\ncmd = {long_cmd}\nssh = %(cmd)s\n\n\
                 [cyclic-proxy]\ntype = sftp\nhost = cyc.example.test\nuser = u\na = %(b)s\nb = %(a)s\nsocks_proxy = %(a)s\n\n\
                 [direct-control]\ntype = sftp\nhost = ok.example.test\nuser = u\n"
            ),
        )
        .unwrap();

        let result = import_rclone(&path).unwrap();
        let server_names: Vec<&str> = result.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(server_names, vec!["direct-control"]);
        for expected_skip in ["oversized-ssh", "cyclic-proxy"] {
            let skip = result
                .skipped
                .iter()
                .find(|s| s.name == expected_skip)
                .unwrap_or_else(|| panic!("expected overflow skip for {expected_skip}"));
            assert!(
                skip.reason.contains("substitution expansion limits"),
                "{}",
                skip.reason
            );
            assert!(!skip.reason.contains("secret-jump-host"));
            assert!(!skip.reason.contains("target.invalid"));
        }
    }

    #[test]
    fn goconfig_reference_names_and_default_scope_match_rclone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            concat!(
                // Expanded inside [DEFAULT] only: `%(h)s` is "" there even though
                // the remote below defines `h`.
                "[DEFAULT]\nvia_default = %(h)s\nloop_a = %(loop_b)s\nloop_b = %(loop_a)s\n\n",
                // `strings.TrimRight(name, ")s")` trims a cutset: `%(jumps)s` reads `jump`.
                "[cutset-ssh]\ntype = sftp\nhost = old.example.test\nuser = u\n",
                "jump = ssh -J bastion.example.test alice@files.example.test\nssh = %(jumps)s\n\n",
                "[default-scope]\ntype = sftp\nhost = d.example.test\nuser = u\n",
                "h = 127.0.0.1:1080\nsocks_proxy = %(via_default)s\n\n",
                "[default-cycle]\ntype = sftp\nhost = c.example.test\nuser = u\nsocks_proxy = %(loop_a)s\n",
            ),
        )
        .unwrap();

        let result = import_rclone(&path).unwrap();
        let skip = |name: &str| result.skipped.iter().find(|s| s.name == name);
        let cutset = skip("cutset-ssh").expect("rclone runs the `jump` command for `%(jumps)s`");
        assert!(cutset.reason.contains("`ssh`"), "{}", cutset.reason);
        assert!(!cutset.reason.contains("bastion"));

        assert!(result.servers.iter().any(|s| s.name == "default-scope"));
        assert!(
            !result.warnings.iter().any(|w| w.name == "default-scope"),
            "rclone resolves `via_default` to \"\" and connects directly"
        );

        let cycle = skip("default-cycle").expect("a [DEFAULT] cycle must not be imported");
        assert!(
            cycle.reason.contains("substitution expansion limits"),
            "{}",
            cycle.reason
        );
    }

    #[test]
    fn goconfig_case_preserving_keys_linear_scan_and_prealloc_bound() {
        // #14: O(n) scan on long unmatched `%(` sequences and valid ref after malformed ones.
        let long_unmatched = "%(".repeat(50_000);
        let start = std::time::Instant::now();
        assert_eq!(goconfig_first_reference(&long_unmatched), None);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "linear scan should finish well under 1s"
        );
        assert_eq!(
            goconfig_first_reference("%(bad)x%()s%(good)s"),
            Some("%(good)s")
        );
        assert_eq!(
            goconfig_first_reference("%(a%(b)x%(good)s"),
            Some("%(good)s")
        );

        // #19 & #20: case-preserving substitution keys and pre-alloc byte limit on repeated refs.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let repeated_refs = "%(chunk)s".repeat(120);
        let chunk_val = "a".repeat(64);
        std::fs::write(
            &path,
            format!(
                "[DEFAULT]\nJUMP =\n\n\
                 [case-diff]\ntype = sftp\nhost = old.example.test\nuser = u\n\
                 jump = ssh -J bastion.example.test alice@files.example.test\nssh = %(jump)s\n\n\
                 [case-same]\ntype = sftp\nhost = direct.example.test\nuser = u\n\
                 JUMP = ssh -J bastion.example.test alice@files.example.test\nssh = %(JUMP)s\n\n\
                 [repeat-overflow]\ntype = sftp\nhost = ov.example.test\nuser = u\n\
                 chunk = {chunk_val}\nsocks_proxy = {repeated_refs}\n\n\
                 [repeat-small]\ntype = sftp\nhost = sm.example.test\nuser = u\n\
                 p = 127.0.0.1:9005\nsocks_proxy = %(p)s\n"
            ),
        )
        .unwrap();

        let result = import_rclone(&path).unwrap();
        // [DEFAULT] JUMP= must NOT shadow lowercase `jump` in [case-diff].
        assert!(
            result
                .skipped
                .iter()
                .any(|s| s.name == "case-diff" && s.reason.contains("`ssh`")),
            "expected case-diff skip: {:?}",
            result
                .skipped
                .iter()
                .map(|s| (&s.name, &s.reason))
                .collect::<Vec<_>>()
        );
        assert!(!result.servers.iter().any(|s| s.name == "case-diff"));

        // Same-case [DEFAULT] JUMP= DOES shadow [case-same] JUMP -> imports direct.
        assert!(result.servers.iter().any(|s| s.name == "case-same"));
        assert!(!result.skipped.iter().any(|s| s.name == "case-same"));

        // Repeated references exceeding 4 KiB skip cleanly without leaking chunk.
        assert!(
            result.skipped.iter().any(|s| s.name == "repeat-overflow"
                && s.reason.contains("substitution expansion limits")),
            "{:?}",
            result
                .skipped
                .iter()
                .map(|s| (&s.name, &s.reason))
                .collect::<Vec<_>>()
        );

        // Small expansion still succeeds and emits its SOCKS5 warning.
        assert!(result.servers.iter().any(|s| s.name == "repeat-small"));
        assert!(result
            .warnings
            .iter()
            .any(|w| w.name == "repeat-small" && w.reason.contains("SOCKS5")));

        // URL-shaped section name with credentials is redacted in rclone warnings.
        let user = "rcuser";
        let pw = "rcTopSecretPw";
        let tok = "rcSecretTok";
        let url_sec = format!("sftp://{user}:{pw}@sftp.example.com?token={tok}");
        let cred_path = dir.path().join("rclone-cred.conf");
        std::fs::write(
            &cred_path,
            format!(
                "[{url_sec}]\ntype = sftp\nhost = sftp.example.com\nuser = u\nsocks_proxy = 127.0.0.1:1080\n"
            ),
        )
        .unwrap();
        let cred_res = import_rclone(&cred_path).unwrap();
        assert_eq!(cred_res.warnings.len(), 1);
        assert_eq!(cred_res.warnings[0].name, "sftp.example.com");
        assert_eq!(cred_res.servers[0].name, "sftp.example.com");
        let cred_json =
            serde_json::to_string(&(&cred_res.servers, &cred_res.skipped, &cred_res.warnings))
                .unwrap();
        for secret in [user, pw, tok] {
            assert!(!cred_json.contains(secret), "{secret} leaked: {cred_json}");
        }

        // RFC 3986 `@` in WebDAV path segments survives intact.
        let dav_path = dir.path().join("rclone-dav-at.conf");
        std::fs::write(
            &dav_path,
            "[dav-at]\ntype = webdav\nurl = https://dav.example.test/users/alice@example.test/files\nuser = alice\n",
        )
        .unwrap();
        let dav_res = import_rclone(&dav_path).unwrap();
        assert_eq!(dav_res.servers.len(), 1);
        assert_eq!(dav_res.servers[0].host, "dav.example.test");
        assert_eq!(
            dav_res.servers[0]
                .options
                .as_ref()
                .and_then(|o| o.get("basePath")),
            Some(&serde_json::json!("/users/alice@example.test/files"))
        );

        // #12 & #13: implicit leading [DEFAULT], colon delimiter, quoted keys, and empty ssh=.
        let goconfig_path = dir.path().join("rclone-goconfig-grammar.conf");
        std::fs::write(
            &goconfig_path,
            concat!(
                "jump = ssh alice@files.example.test\n\n",
                "[implicit-default]\ntype = sftp\nhost = old.example.test\nuser = u\nssh = %(jump)s\n\n",
                "[colon-ssh]\ntype = sftp\nhost = old.example.test\nuser = u\nssh: ssh alice@files.example.test\n\n",
                "[quoted-ssh]\ntype = sftp\nhost = old.example.test\nuser = u\n\"ssh\" = ssh alice@files.example.test\n\n",
                "[backtick-ssh]\ntype = sftp\nhost = old.example.test\nuser = u\n`ssh`: ssh alice@files.example.test\n\n",
                "[direct-empty]\ntype = sftp\nhost = ok.example.test\nuser = u\nssh =\n",
            ),
        )
        .unwrap();
        let gc = import_rclone(&goconfig_path).unwrap();
        // Leading assignment must not create an importable `DEFAULT` profile.
        let imported_names: Vec<&str> = gc.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(imported_names, vec!["direct-empty"]);
        for expected_skip in [
            "implicit-default",
            "colon-ssh",
            "quoted-ssh",
            "backtick-ssh",
        ] {
            assert!(
                gc.skipped
                    .iter()
                    .any(|s| s.name == expected_skip && s.reason.contains("`ssh`")),
                "expected external ssh skip for {expected_skip}: {:?}",
                gc.skipped
                    .iter()
                    .map(|s| (&s.name, &s.reason))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn dotted_parent_transport_lookup_is_cached_across_aliases() {
        let mut sections: HashMap<String, RcloneRemote> = HashMap::new();
        let mut root = RcloneRemote::new();
        root.insert("type".into(), "sftp".into());
        root.insert("host".into(), "base.example.com".into());
        root.insert("socks_proxy".into(), "localhost:9005".into());
        sections.insert("a".into(), root);

        let mut name = "a".to_string();
        for level in 1..=12 {
            name.push_str(&format!(".l{level}"));
            let mut sec = RcloneRemote::new();
            sec.insert("type".into(), "sftp".into());
            sec.insert("host".into(), format!("h{level}.example.com"));
            sections.insert(name.clone(), sec);
        }
        let deep_base = name.clone();
        let mut cleared = RcloneRemote::new();
        cleared.insert("type".into(), "sftp".into());
        cleared.insert("host".into(), "cleared.example.com".into());
        cleared.insert("socks_proxy".into(), String::new());
        let cleared_name = format!("{deep_base}.cleared");
        sections.insert(cleared_name.clone(), cleared);

        let mut cache = RcloneTransportMemo::default();
        let mut hops = 0usize;
        let deep_sec = &sections[&deep_base];
        for _ in 0..200 {
            let t = resolve_rclone_transport_cached(
                &mut cache,
                &sections,
                deep_sec,
                &deep_base,
                ImportSourceKind::RcloneFile,
                true,
                &mut hops,
            );
            assert!(t.has_socks_proxy);
            assert!(!t.has_http_proxy);
            assert!(!t.has_external_ssh);
        }
        // Only the first lookup walks the 13-level chain (3 keys * 13 = 39 hops);
        // the remaining 199 alias lookups hit the cache with 0 extra hops.
        assert_eq!(
            hops, 39,
            "expected cached lookup across 200 aliases, got {hops} hops"
        );

        let cleared_sec = &sections[&cleared_name];
        let cleared_t = resolve_rclone_transport_cached(
            &mut cache,
            &sections,
            cleared_sec,
            &cleared_name,
            ImportSourceKind::RcloneFile,
            true,
            &mut hops,
        );
        assert!(
            !cleared_t.has_socks_proxy,
            "explicit empty child override must stay cleared"
        );
    }

    #[test]
    fn dotted_descendants_memoize_ancestors_in_linear_hops() {
        let mut sections: HashMap<String, RcloneRemote> = HashMap::new();
        let mut root = RcloneRemote::new();
        root.insert("type".into(), "sftp".into());
        root.insert("host".into(), "base.example.com".into());
        root.insert("socks_proxy".into(), "localhost:9005".into());
        sections.insert("chain".into(), root);

        let mut names = vec!["chain".to_string()];
        let mut cur = "chain".to_string();
        for level in 1..=50 {
            cur.push_str(&format!(".d{level}"));
            let mut sec = RcloneRemote::new();
            sec.insert("type".into(), "sftp".into());
            sec.insert("host".into(), format!("h{level}.example.com"));
            sections.insert(cur.clone(), sec);
            names.push(cur.clone());
        }

        let mut memo = RcloneTransportMemo::default();
        let mut hops = 0usize;
        // Walk all 51 distinct descendants from deepest up to root: each
        // (section, key) must be visited at most once (51 * 3 = 153 hops,
        // rather than quadratic 51*52/2*3 = 3978).
        for name in names.iter().rev() {
            let t = resolve_rclone_transport_cached(
                &mut memo,
                &sections,
                &sections[name],
                name,
                ImportSourceKind::RcloneFile,
                true,
                &mut hops,
            );
            assert!(t.has_socks_proxy);
            assert!(!t.has_http_proxy);
            assert!(!t.has_external_ssh);
        }
        assert_eq!(
            hops,
            names.len() * 3,
            "expected strictly linear ancestor memoization, got {hops} hops"
        );
    }

    #[test]
    fn goconfig_oversized_literal_rejects_before_cloning() {
        let huge = "a".repeat(GOCONFIG_MAX_EXPANDED_BYTES + 1024);
        let mut default_sec = RcloneRemote::new();
        default_sec.insert("huge".into(), huge.clone());
        let mut owning = RcloneRemote::new();
        owning.insert("local_huge".into(), huge.clone());

        assert_eq!(
            expand_goconfig_substitutions(&owning, Some(&default_sec), "%(huge)s"),
            Err(SubstitutionOverflow)
        );
        assert_eq!(
            expand_goconfig_substitutions(&owning, None, "%(local_huge)s"),
            Err(SubstitutionOverflow)
        );
        assert!(expand_goconfig_substitutions(&owning, None, &huge).is_ok());
    }

    #[test]
    fn unchanged_literal_oauth_token_is_not_a_substitution_overflow() {
        let token = "x".repeat(GOCONFIG_MAX_EXPANDED_BYTES + 1);
        let blob = serde_json::json!({"access_token": token}).to_string();
        let result = import_text(
            &format!("[drive]\ntype = drive\ntoken = {blob}\n"),
            "literal-oauth-token",
        );
        let server = imported(&result, "drive");
        let secrets = result.provider_secrets.get(&server.id).unwrap();
        let oauth = secrets.oauth.as_deref().unwrap();
        let oauth: serde_json::Value = serde_json::from_str(oauth).unwrap();
        assert_eq!(oauth["access_token"], token);
    }

    #[test]
    fn shared_literal_default_is_reused_without_large_copies() {
        let mut sections = HashMap::new();
        sections.insert(
            "DEFAULT".to_string(),
            RcloneRemote::from([(
                "shared".to_string(),
                "x".repeat(GOCONFIG_MAX_EXPANDED_BYTES + 1),
            )]),
        );
        let names: Vec<String> = (0..64).map(|i| format!("remote-{i}")).collect();
        for name in &names {
            sections.insert(
                name.clone(),
                RcloneRemote::from([
                    ("type".to_string(), "sftp".to_string()),
                    ("host".to_string(), "files.example.test".to_string()),
                    ("ssh".to_string(), "%(shared)s".to_string()),
                ]),
            );
        }

        let mut memo = RcloneTransportMemo::default();
        let mut hops = 0usize;
        for name in &names {
            let transport = resolve_rclone_transport_cached(
                &mut memo,
                &sections,
                &sections[name],
                name,
                ImportSourceKind::RcloneFile,
                true,
                &mut hops,
            );
            assert!(transport.substitution_overflow, "{name}");
        }

        assert_eq!(memo.defaults.values_expanded, names.len());
        assert_eq!(hops, names.len() * 3);
    }

    #[test]
    fn shrinking_default_reference_does_not_force_large_copies() {
        let long_reference = format!("%({})s", "x".repeat(GOCONFIG_MAX_EXPANDED_BYTES + 100));
        let mut sections = HashMap::new();
        sections.insert(
            "DEFAULT".to_string(),
            RcloneRemote::from([("shared".to_string(), long_reference)]),
        );
        let names: Vec<String> = (0..64).map(|index| format!("remote-{index}")).collect();
        for name in &names {
            sections.insert(
                name.clone(),
                RcloneRemote::from([
                    ("type".to_string(), "sftp".to_string()),
                    ("host".to_string(), "files.example.test".to_string()),
                    ("socks_proxy".to_string(), "%(shared)s".to_string()),
                ]),
            );
        }

        let mut memo = RcloneTransportMemo::default();
        let mut hops = 0usize;
        for name in &names {
            let transport = resolve_rclone_transport_cached(
                &mut memo,
                &sections,
                &sections[name],
                name,
                ImportSourceKind::RcloneFile,
                true,
                &mut hops,
            );
            assert!(!transport.substitution_overflow, "{name}");
        }
        assert_eq!(memo.defaults.values_expanded, names.len());
        assert_eq!(hops, names.len() * 3);
    }

    #[test]
    fn numbered_goconfig_keys_resolve_external_ssh_and_reset_per_section() {
        let parsed = parse_rclone_goconfig_raw_sections("[a]\n- = one\n[b]\n- = two\n");
        assert_eq!(parsed["a"].get("#1").map(String::as_str), Some("one"));
        assert_eq!(parsed["b"].get("#1").map(String::as_str), Some("two"));
        assert!(!parsed["a"].contains_key("#2"));
        assert!(!parsed["b"].contains_key("#2"));

        let result = import_text(
            "[numbered]\ntype = sftp\nhost = old.example.test\nuser = alice\n- = ssh files.example.test\nssh = %(#1)s\n\n\
             [missing]\ntype = sftp\nhost = direct.example.test\nuser = alice\nssh = %(#2)s\n",
            "numbered-goconfig-keys",
        );
        let numbered = result
            .skipped
            .iter()
            .find(|skip| skip.name == "numbered")
            .unwrap();
        assert!(numbered.reason.contains("`ssh`"));
        assert!(!numbered.reason.contains("files.example.test"));
        assert!(result.servers.iter().any(|server| server.name == "missing"));
    }

    #[test]
    fn effective_goconfig_backend_controls_external_ssh_checks() {
        let result = import_text(
            "[conflict]\ntype = sftp\nTYPE = ftp\nhost = old.example.test\nuser = alice\nssh = ssh files.example.test\n\n\
             [ordinary-ftp]\ntype = ftp\nhost = ftp.example.test\nuser = alice\n",
            "effective-backend-type",
        );
        let conflict = result
            .skipped
            .iter()
            .find(|skip| skip.name == "conflict")
            .unwrap();
        assert!(conflict.reason.contains("`ssh`"));
        assert!(!conflict.reason.contains("files.example.test"));
        assert!(result
            .servers
            .iter()
            .any(|server| server.name == "ordinary-ftp"));
    }

    #[test]
    fn goconfig_duplicate_assignments_control_backend_and_connection_fields() {
        let result = import_text(
            "[site]\ntype: sftp\nhost = old.example.test\nhost: files.example.test\nuser = alice\n\n\
             [ordinary]\ntype = sftp\nhost = ordinary.example.test\nuser = bob\n",
            "effective-connection-fields",
        );

        assert_eq!(imported(&result, "site").host, "files.example.test");
        assert_eq!(imported(&result, "ordinary").host, "ordinary.example.test");
    }

    #[test]
    fn effective_inherited_fields_include_empty_and_explicit_overrides() {
        let result = import_text(
            "[parent]\ntype = sftp\nhost = parent.example.test\nuser = alice\nport = 2222\n\n\
             [parent.child]\nhost = child.example.test\n\n\
             [parent.explicit]\nhost = explicit.example.test\nuser = bob\nport = 2022\n\n\
             [parent.substituted]\nhost = substituted.example.test\nport_override = 2023\nport = %(port_override)s\n\n\
             [parent.empty]\nhost = empty.example.test\nuser =\nport =\n",
            "effective-inherited-fields",
        );

        let child = imported(&result, "parent.child");
        assert_eq!(child.host, "child.example.test");
        assert_eq!(child.username, "alice");
        assert_eq!(child.port, 2222);
        let explicit = imported(&result, "parent.explicit");
        assert_eq!(explicit.username, "bob");
        assert_eq!(explicit.port, 2022);
        let substituted = imported(&result, "parent.substituted");
        assert_eq!(substituted.username, "alice");
        assert_eq!(substituted.port, 2023);
        let empty = imported(&result, "parent.empty");
        assert_eq!(empty.username, "");
        assert_eq!(empty.port, 22);
    }

    #[test]
    fn quoted_key_file_expansion_error_sanitizes_the_section_name() {
        let secret = "RCLONE_KEY_PATH_SECRET";
        let input = format!(
            "[sftp://alice:{secret}@files.example.test]\ntype = sftp\nhost = files.example.test\n\"key_file\" = {}\n",
            "${HOME}".repeat(5000)
        );
        let path = tmp_write(
            &input,
            &format!("aeroftp-test-key-path-error-{}.conf", std::process::id()),
        );
        let _env = crate::test_env::lock();
        let variable = "AEROFTP_TEST_KEY_PATH_HOME";
        let previous = std::env::var_os(variable);
        std::env::set_var(variable, "h");
        let input = input.replace("${HOME}", &format!("${{{variable}}}"));
        std::fs::write(&path, input).unwrap();
        let error = match import_rclone(&path) {
            Ok(_) => panic!("oversized key_file expansion must be refused"),
            Err(error) => error,
        };
        match previous {
            Some(value) => std::env::set_var(variable, value),
            None => std::env::remove_var(variable),
        }
        std::fs::remove_file(&path).ok();
        assert!(error.contains("expands past 4096 bytes"), "{error}");
        assert!(error.contains("check its environment variables"), "{error}");
        assert!(!error.contains(secret), "{error}");
    }

    #[test]
    fn only_failed_fields_consumed_by_the_backend_skip_the_remote() {
        let result = import_text(
            "[parent]\ntype = ftp\nhost = parent.example.test\nuser = alice\nport = 2121\nssh = %(ssh)s\n\n\
             [parent.ftp]\nhost = ftp.example.test\n\n\
             [parent.sftp]\ntype = sftp\nhost = sftp.example.test\nport = %(port)s\n",
            "per-key-expansion-failures",
        );

        assert_eq!(imported(&result, "parent.ftp").host, "ftp.example.test");
        let failed = result
            .skipped
            .iter()
            .find(|skip| skip.name == "parent.sftp")
            .unwrap();
        assert!(failed.reason.contains("port"), "{}", failed.reason);
        assert!(
            failed.reason.contains("expansion limits"),
            "{}",
            failed.reason
        );
    }

    #[test]
    fn wrappers_check_unresolved_fields_on_every_dependency() {
        let result = import_text(
            "[base]\ntype = sftp\nhost = base.example.test\nuser = alice\nport = 2222\n\n\
             [mid]\ntype = alias\nremote = base:docs\n\n\
             [outer]\ntype = alias\nremote = mid:outer\n\n\
             [broken]\ntype = sftp\nhost = broken.example.test\nuser = bob\nport = %(port)s\n\n\
             [broken-mid]\ntype = alias\nremote = broken:docs\n\n\
             [broken-outer]\ntype = alias\nremote = broken-mid:outer\n",
            "wrapper-dependency-failures",
        );
        let outer = imported(&result, "outer");
        assert_eq!(outer.host, "base.example.test");
        assert_eq!(outer.port, 2222);
        let refused = result
            .skipped
            .iter()
            .find(|skip| skip.name == "broken-outer")
            .unwrap();
        assert!(refused.reason.contains("dependency"), "{}", refused.reason);
        assert!(refused.reason.contains("port"), "{}", refused.reason);
    }

    #[test]
    fn pcloud_region_follows_the_normalized_hostname() {
        let result = import_text(
            "[us]\ntype = pcloud\nhostname = https://api.pcloud.com?tenant=eapi\n\
             token = {\"access_token\":\"t\",\"token_type\":\"bearer\"}\n\n\
             [eu]\ntype = pcloud\nhostname = eapi.pcloud.com\n\
             token = {\"access_token\":\"t\",\"token_type\":\"bearer\"}\n",
            "pcloud-normalized-region",
        );
        for (name, host, region) in [
            ("us", "api.pcloud.com", "us"),
            ("eu", "eapi.pcloud.com", "eu"),
        ] {
            let server = imported(&result, name);
            assert_eq!(server.host, host);
            assert_eq!(
                server
                    .options
                    .as_ref()
                    .and_then(|options| options.get("region"))
                    .and_then(|value| value.as_str()),
                Some(region)
            );
            // With the token, which is what the connection reads.
            let token = result.provider_secrets[&server.id].oauth.as_deref();
            assert_eq!(
                token.and_then(crate::providers::oauth2::token_json_region),
                Some(region.to_string()),
                "{name}"
            );
        }
    }

    #[test]
    fn ftp_tls_modes_are_consumed_and_failed_modes_never_select_cleartext() {
        let config = "[parent]\ntype = ftp\nhost = parent.example.test\nuser = alice\nexplicit_tls = true\n\n\
             [parent.good]\nhost = good.example.test\n\n\
             [parent.bad]\nhost = bad.example.test\ncycle = %(cycle)s\nexplicit_tls = %(cycle)s\n";
        let raw = parse_rclone_goconfig_raw_sections(config);
        let mut peak = 0;
        let (_, unresolved) = materialize_rclone_inherited_fields(&raw, &mut peak).unwrap();
        assert!(
            unresolved
                .get("parent.bad")
                .is_some_and(|keys| keys.contains("explicit_tls")),
            "{unresolved:?}"
        );
        let result = import_text(config, "ftp-consumed-tls");
        let good = imported(&result, "parent.good");
        assert_eq!(
            good.options
                .as_ref()
                .and_then(|options| options.get("tlsMode"))
                .and_then(|value| value.as_str()),
            Some("explicit")
        );
        let bad = result
            .skipped
            .iter()
            .find(|skip| skip.name == "parent.bad")
            .unwrap_or_else(|| {
                let skips: Vec<(&str, &str)> = result
                    .skipped
                    .iter()
                    .map(|skip| (skip.name.as_str(), skip.reason.as_str()))
                    .collect();
                let servers: Vec<&str> = result
                    .servers
                    .iter()
                    .map(|server| server.name.as_str())
                    .collect();
                panic!("missing parent.bad: skips={skips:?}, servers={servers:?}")
            });
        assert!(bad.reason.contains("explicit_tls"), "{}", bad.reason);
    }

    #[test]
    fn expanded_drime_selector_does_not_leak_its_access_token() {
        let token = "DRIME_EXPANDED_TOKEN_SECRET";
        let result = import_text(
            &format!(
                "[drime]\ntype = drime\naccess_token = {token}\nworkspace_id = %(access_token)s\n"
            ),
            "drime-expanded-secret",
        );
        assert!(result.servers.is_empty());
        assert_eq!(result.skipped.len(), 1);
        assert!(result.skipped[0].reason.contains("workspace_id"));
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains(token), "{serialized}");
    }

    #[test]
    fn expanded_cloudinary_prefix_does_not_leak_its_api_secret() {
        let secret = "CLOUDINARY_EXPANDED_API_SECRET";
        let result = import_text(
            &format!(
                "[cloudinary]\ntype = cloudinary\ncloud_name = example\napi_key = key\napi_secret = {secret}\nupload_prefix = %(api_secret)s\n"
            ),
            "cloudinary-expanded-secret",
        );
        assert!(result.servers.is_empty());
        assert_eq!(result.skipped.len(), 1);
        assert!(result.skipped[0].reason.contains("upload_prefix"));
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains(secret), "{serialized}");
    }

    #[test]
    fn quoted_values_end_at_the_last_delimiter_before_a_suffix() {
        let result = import_text(
            "[empty]\ntype = sftp\nhost = direct.example.test\nuser = alice\nssh = `` # direct\n\n\
             [nonempty]\ntype = sftp\nhost = wrapped.example.test\nuser = alice\nssh = `ssh files.example.test` # suffix\n",
            "quoted-value-last-delimiter",
        );
        assert!(result.servers.iter().any(|server| server.name == "empty"));
        let wrapped = result
            .skipped
            .iter()
            .find(|skip| skip.name == "nonempty")
            .unwrap();
        assert!(
            wrapped.reason.contains("external ssh"),
            "{}",
            wrapped.reason
        );
    }

    #[test]
    fn inherited_materialization_stops_at_the_budget_before_unbounded_copies() {
        let mut input = String::from("[parent]\ntype = sftp\n");
        for index in 0..256 {
            input.push_str(&format!(
                "v{index} = {}\n",
                "x".repeat(GOCONFIG_MAX_EXPANDED_BYTES)
            ));
        }
        for index in 0..9000 {
            input.push_str(&format!(
                "[parent.c{index}]\nhost = c{index}.example.test\n"
            ));
        }
        let path = tmp_write(
            &input,
            &format!(
                "aeroftp-test-inheritance-budget-{}.conf",
                std::process::id()
            ),
        );
        let error = match import_rclone(&path) {
            Ok(_) => panic!("the inherited copies must be refused"),
            Err(error) => error,
        };
        std::fs::remove_file(&path).ok();
        assert!(error.contains("expands to more than 64 MB"), "{error}");
        let raw = parse_rclone_goconfig_raw_sections(&input);
        let mut peak = 0;
        assert!(materialize_rclone_inherited_fields(&raw, &mut peak).is_err());
        assert!(peak > MAX_RCLONE_EXPANDED_BYTES, "peak={peak}");
        println!("inherited materialization peak bytes: {peak}");
        assert!(
            peak <= MAX_RCLONE_EXPANDED_BYTES + GOCONFIG_MAX_EXPANDED_BYTES + 64,
            "peak={peak}"
        );
    }

    #[test]
    fn overridden_fields_cannot_cause_unbounded_ancestor_work() {
        let mut input = String::new();
        let mut section = "root".to_string();
        for depth in 0..1500 {
            input.push_str(&format!("[{section}]\ntype = sftp\n"));
            for field in 0..200 {
                input.push_str(&format!("v{field} = {depth}\n"));
            }
            section.push_str(&format!(".d{depth}"));
        }
        let raw = parse_rclone_goconfig_raw_sections(&input);
        let mut peak = 0;
        let error = match materialize_rclone_inherited_fields(&raw, &mut peak) {
            Ok(_) => panic!("deep overridden ancestor work must be refused"),
            Err(error) => error,
        };
        assert!(error.contains("ancestor-resolution work limit"), "{error}");
    }

    #[test]
    fn consumed_key_table_covers_every_map_remote_arm_and_detects_a_new_read() {
        let body = source_fn_body("fn map_remote(");
        // Only the backend match's own arms (exactly 8 spaces): a nested
        // match arm (the hosted-Nextcloud host recovery inside the webdav
        // arm) is not a backend arm and must not absorb the key reads that
        // follow it into its span.
        let arms = regex::Regex::new(r#"(?m)^ {8}"([^"]+)"\s*=>"#).unwrap();
        let reads = regex::Regex::new(
            r#"(?:get_str|get_password|get_plain_secret|get_aeroftp_plain_secret|get_port)\(\s*"([^"]+)"|remote\.get\(\s*"([^"]+)"\)"#,
        )
        .unwrap();
        let missing = |body: &str| {
            let markers: Vec<_> = arms.captures_iter(body).collect();
            let mut missing = Vec::new();
            for (index, marker) in markers.iter().enumerate() {
                let backend = marker.get(1).unwrap().as_str();
                let start = marker.get(0).unwrap().end();
                let end = markers
                    .get(index + 1)
                    .map(|next| next.get(0).unwrap().start())
                    .unwrap_or(body.len());
                for read in reads.captures_iter(&body[start..end]) {
                    let key = read.get(1).or_else(|| read.get(2)).unwrap().as_str();
                    if !rclone_field_is_consumed(backend, key) {
                        missing.push(format!("{backend}:{key}"));
                    }
                }
            }
            missing
        };
        // The 8-space anchor must still find the top-level arms: if a future
        // re-indent silently drops them all, the guard would pass vacuously.
        let found: Vec<&str> = arms
            .captures_iter(body)
            .map(|marker| marker.get(1).unwrap().as_str())
            .collect();
        assert!(
            found.contains(&"webdav") && found.contains(&"ftp"),
            "arm scan lost the top-level arms: {found:?}"
        );
        assert!(missing(body).is_empty(), "{:?}", missing(body));
        let mutated = body.replacen(
            "\"ftp\" => {",
            "\"ftp\" => { remote.get(\"source_scan_sentinel\"); }",
            1,
        );
        assert_eq!(missing(&mutated), ["ftp:source_scan_sentinel"]);
    }

    #[test]
    fn credential_bearing_backend_is_sanitized_in_userinfo_rejection() {
        let result = import_text(
            "[secret-type]\ntype = ftp\n\"type\" = ftp://alice:pw@host?token=x\nhost = bob@server.example.test\n\n\
             [ordinary-userinfo]\ntype = ftp\nhost = carol@files.example.test\n",
            "sanitized-backend-userinfo-rejection",
        );

        let rejected = result
            .skipped
            .iter()
            .find(|skip| skip.name == "secret-type")
            .unwrap();
        assert!(rejected.reason.contains("host must not contain userinfo"));
        let ordinary = result
            .skipped
            .iter()
            .find(|skip| skip.name == "ordinary-userinfo")
            .unwrap();
        assert!(ordinary
            .reason
            .starts_with("ftp host must not contain userinfo"));
        let serialized = serde_json::to_string(&result).unwrap();
        for secret in ["alice", "pw", "token=x"] {
            assert!(!serialized.contains(secret), "{serialized}");
        }
    }

    #[test]
    fn export_skip_names_strip_credentials_and_query_secrets() {
        let mut outcome = RcloneExportOutcome::default();
        outcome.skip(
            "ftp://alice:pw@files.example.test?token=RCLONE_EXPORT_NAME_SECRET",
            "refused",
        );
        assert_eq!(outcome.skipped[0].name, "files.example.test");
        let serialized = format!("{outcome:?}");
        for secret in ["alice", "pw", "RCLONE_EXPORT_NAME_SECRET"] {
            assert!(!serialized.contains(secret), "{serialized}");
        }
    }

    #[test]
    fn depth_limited_default_expansion_does_not_poison_later_shallow_remote() {
        let mut config = String::from("[DEFAULT]\n");
        for index in 0..GOCONFIG_MAX_DEFAULT_RECURSION {
            config.push_str(&format!("v{index} = %(v{})s\n", index + 1));
        }
        config.push_str(&format!(
            "v{} = 127.0.0.1:1080\n\n",
            GOCONFIG_MAX_DEFAULT_RECURSION
        ));
        config.push_str(
            "[a-deep]\ntype = sftp\nhost = deep.example.test\nuser = alice\nsocks_proxy = %(v0)s\n\n\
             [z-shallow]\ntype = sftp\nhost = shallow.example.test\nuser = alice\nsocks_proxy = %(v32)s\n",
        );

        let result = import_text(&config, "depth-dependent-default-rejections");
        assert!(result
            .skipped
            .iter()
            .any(|skip| skip.name == "a-deep"
                && skip.reason.contains("substitution expansion limits")));
        assert!(result
            .servers
            .iter()
            .any(|server| server.name == "z-shallow"));
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.name == "z-shallow" && warning.reason.contains("SOCKS5")));
    }

    #[test]
    fn host_only_ipv6_literals_survive_ftp_and_sftp_import() {
        let result = import_text(
            "[loopback-sftp]\ntype = sftp\nhost = ::1\nport = 2222\nuser = alice\n\n\
             [documentation-ftp]\ntype = ftp\nhost = 2001:db8::abcd\nport = 2121\nuser = alice\n\n\
             [bracketed-sftp]\ntype = sftp\nhost = [::1]\nport = 2223\nuser = alice\n",
            "host-only-ipv6",
        );

        assert_eq!(result.servers.len(), 3, "{:?}", result.skipped);
        for (name, host, port) in [
            ("loopback-sftp", "[::1]", 2222),
            ("documentation-ftp", "[2001:db8::abcd]", 2121),
            ("bracketed-sftp", "[::1]", 2223),
        ] {
            let server = result
                .servers
                .iter()
                .find(|server| server.name == name)
                .unwrap();
            assert_eq!(server.host, host);
            assert_eq!(server.port, port);
        }
    }

    #[test]
    fn leading_dot_section_inherits_default_while_missing_parent_stops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "\
[DEFAULT]
ssh = ssh jump.example.test

[.team]
type = sftp
host = team.example.test
user = alice

[.team.cleared]
type = sftp
host = cleared.example.test
user = alice
ssh =

[base]
type = sftp
host = base.example.test
user = alice
ssh = ssh base-jump.example.test

[base.orphan.leaf]
type = sftp
host = leaf.example.test
user = alice
",
        )
        .unwrap();
        let res = import_rclone(&path).unwrap();
        let imported: Vec<&str> = res.servers.iter().map(|s| s.name.as_str()).collect();
        let skipped: Vec<&str> = res.skipped.iter().map(|s| s.name.as_str()).collect();
        assert!(skipped.contains(&".team"), "skipped: {skipped:?}");
        assert!(
            imported.contains(&".team.cleared"),
            "imported: {imported:?}"
        );
        assert!(
            imported.contains(&"base.orphan.leaf"),
            "missing intermediate parent must stop lookup: {imported:?}"
        );
    }

    #[test]
    fn ftp_remote_ignores_unused_cyclic_ssh_while_sftp_skips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "\
[ftp-with-cyclic-ssh]
type = ftp
host = ftp.example.test
user = alice
ssh = %(ssh)s

[sftp-with-cyclic-ssh]
type = sftp
host = sftp.example.test
user = alice
ssh = %(ssh)s
",
        )
        .unwrap();
        let res = import_rclone(&path).unwrap();
        assert!(res.servers.iter().any(|s| s.name == "ftp-with-cyclic-ssh"));
        assert!(res.skipped.iter().any(|s| s.name == "sftp-with-cyclic-ssh"));
    }

    #[test]
    fn goconfig_triple_quoted_keys_and_backtick_or_triple_quoted_values() {
        assert_eq!(
            split_goconfig_assignment(r#""""ssh""" = ssh alice@files.example.test"#),
            Some(("ssh".into(), "ssh alice@files.example.test".into()))
        );
        assert_eq!(
            split_goconfig_assignment("ssh = ``"),
            Some(("ssh".into(), String::new()))
        );
        assert_eq!(
            split_goconfig_assignment(r#"ssh = """""""#),
            Some(("ssh".into(), String::new()))
        );
        assert_eq!(
            split_goconfig_assignment(r#"ssh = """ssh alice@files.example.test""""#),
            Some(("ssh".into(), "ssh alice@files.example.test".into()))
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "\
[parent]
type = sftp
host = parent.example.test
user = alice
\"\"\"ssh\"\"\" = ssh jump.example.test

[parent.backtick-clear]
type = sftp
host = bt.example.test
user = alice
ssh = ``

[parent.triple-clear]
type = sftp
host = tq.example.test
user = alice
ssh = \"\"\"\"\"\"
",
        )
        .unwrap();
        let res = import_rclone(&path).unwrap();
        assert!(res.skipped.iter().any(|s| s.name == "parent"));
        assert!(res
            .servers
            .iter()
            .any(|s| s.name == "parent.backtick-clear"));
        assert!(res.servers.iter().any(|s| s.name == "parent.triple-clear"));
    }

    #[test]
    fn goconfig_quoted_key_with_trailing_tokens_before_separator_skips_external_ssh_and_imports_empty(
    ) {
        assert_eq!(
            split_goconfig_assignment(r#""ssh" note = ssh files.example.test"#),
            Some(("ssh".into(), "ssh files.example.test".into()))
        );
        assert_eq!(
            split_goconfig_assignment(r#""""ssh""" note = ssh files.example.test"#),
            Some(("ssh".into(), "ssh files.example.test".into()))
        );
        assert_eq!(
            split_goconfig_assignment("`ssh` note : ssh files.example.test"),
            Some(("ssh".into(), "ssh files.example.test".into()))
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "\
[ext-quoted]
type = sftp
host = direct.example.test
user = alice
\"ssh\" note = ssh files.example.test

[ext-triple]
type = sftp
host = direct2.example.test
user = alice
\"\"\"ssh\"\"\" note = ssh files.example.test

[empty-quoted]
type = sftp
host = ok.example.test
user = alice
\"ssh\" note =
",
        )
        .unwrap();
        let res = import_rclone(&path).unwrap();
        assert!(res.skipped.iter().any(|s| s.name == "ext-quoted"));
        assert!(!res.servers.iter().any(|s| s.name == "ext-quoted"));
        assert!(res.skipped.iter().any(|s| s.name == "ext-triple"));
        assert!(!res.servers.iter().any(|s| s.name == "ext-triple"));
        assert!(res.servers.iter().any(|s| s.name == "empty-quoted"));
        assert!(!res.skipped.iter().any(|s| s.name == "empty-quoted"));
    }

    #[test]
    fn rclone_skipped_entries_sanitize_url_shaped_section_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let ssh_secret = "RcloneSkipSshSecret11";
        let ovf_secret = "RcloneSkipOvfSecret22";
        let ssh_sec = format!("sftp://alice:{ssh_secret}@files.example.test");
        let ovf_sec = format!("sftp://bob:{ovf_secret}@files.example.test");
        std::fs::write(
            &path,
            format!(
                "\
[{ssh_sec}]
type = sftp
host = files.example.test
user = alice
ssh = ssh jump.example.test

[{ovf_sec}]
type = sftp
host = files.example.test
user = bob
socks_proxy = %(socks_proxy)s
"
            ),
        )
        .unwrap();
        let res = import_rclone(&path).unwrap();
        assert_eq!(res.skipped.len(), 2);
        let serialized = serde_json::to_string(&(&res.skipped, &res.warnings)).unwrap();
        for secret in [ssh_secret, ovf_secret] {
            assert!(
                !serialized.contains(secret),
                "secret {secret} leaked in rclone skipped report: {serialized}"
            );
        }

        // Template mode must preserve the real start_line while sanitizing
        // TemplateSkippedBlock.name as well.
        let tpl_secret = "TplSkipSecret33";
        let tpl_sec = format!("sftp://carol:{tpl_secret}@files.example.test");
        let tpl = format!(
            "\n\n[{tpl_sec}]\ntype = sftp\nhost = files.example.test\nuser = carol\nssh = ssh jump.example.test\n"
        );
        let tpl_out =
            evaluate_template_text(&tpl, None, "test.tpl", &TemplateSecretPolicy::default())
                .unwrap();
        assert_eq!(tpl_out.skipped.len(), 1);
        assert_eq!(tpl_out.skipped[0].start_line, 3);
        let tpl_json = serde_json::to_string(&(&tpl_out.skipped, &tpl_out.warnings)).unwrap();
        assert!(
            !tpl_json.contains(tpl_secret),
            "template skipped report leaked secret: {tpl_json}"
        );
    }

    #[test]
    fn import_rclone_refuses_userinfo_in_host_bearing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "\
[bad-ftp]
type = ftp
host = ftp://alice:SuperSecret!@ftp.example.test

[bad-sftp]
type = sftp
host = bob:SuperSecret!@sftp.example.test

[bad-s3]
type = s3
provider = Other
endpoint = https://AKIA:SuperSecret!@s3.example.test

[bad-pcloud]
type = pcloud
hostname = carol:SuperSecret!@api.pcloud.com

[bad-swift]
type = swift
auth = https://dave:SuperSecret!@auth.example.test/v3

[ok-s3-path]
type = s3
provider = Other
endpoint = https://s3.example.test/@public
access_key_id = AKIAOK
",
        )
        .unwrap();

        let result = import_rclone(&path).unwrap();
        let names: Vec<&str> = result.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["ok-s3-path"]);
        assert_eq!(result.skipped.len(), 5, "skipped count mismatch");

        let expected = [
            ("bad-ftp", "ftp", "host"),
            ("bad-sftp", "sftp", "host"),
            ("bad-s3", "s3", "endpoint"),
            ("bad-pcloud", "pcloud", "hostname"),
            ("bad-swift", "swift", "auth"),
        ];
        for (name, backend, key) in expected {
            let entry = result
                .skipped
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("missing skipped entry for {name}"));
            assert_eq!(
                entry.reason,
                format!(
                    "{backend} {key} must not contain userinfo (@); set credentials in their dedicated fields instead"
                ),
                "{name}: unexpected skip reason"
            );
            for forbidden in [
                "SuperSecret",
                "alice",
                "bob",
                "AKIA",
                "carol",
                "dave",
                "example.test",
                "api.pcloud.com",
            ] {
                assert!(
                    !entry.reason.contains(forbidden),
                    "{name}: reason leaked `{forbidden}`: {}",
                    entry.reason
                );
            }
        }
    }

    #[test]
    fn test_map_ftp() {
        let mut remote = HashMap::new();
        remote.insert("type".into(), "ftp".into());
        remote.insert("host".into(), "ftp.example.com".into());
        remote.insert("user".into(), "admin".into());
        remote.insert("port".into(), "21".into());

        let mapped = map_remote("test-ftp", &remote, None, ImportSourceKind::RcloneFile)
            .expect("should map FTP");
        assert_eq!(mapped.protocol, "ftp");
        assert_eq!(mapped.host, "ftp.example.com");
        assert_eq!(mapped.port, 21);
        assert_eq!(mapped.username, "admin");
    }

    #[test]
    fn test_map_ftps() {
        let mut remote = HashMap::new();
        remote.insert("type".into(), "ftp".into());
        remote.insert("host".into(), "ftps.example.com".into());
        remote.insert("user".into(), "secure".into());
        remote.insert("tls".into(), "true".into());

        let mapped = map_remote("test-ftps", &remote, None, ImportSourceKind::RcloneFile)
            .expect("should map FTPS");
        assert_eq!(mapped.protocol, "ftps");
    }

    #[test]
    fn test_map_unsupported() {
        let mut remote = HashMap::new();
        remote.insert("type".into(), "fichier".into());

        assert!(map_remote("unsupported", &remote, None, ImportSourceKind::RcloneFile).is_err());
    }

    /// Issue #214: rclone stores `token = {"access_token", "refresh_token",
    /// "expiry"}` per `[remote]`. The importer converts the blob to the
    /// AeroFTP `StoredTokens` shape (Unix `expires_at` instead of RFC 3339
    /// `expiry`) so the destination vault writes it back verbatim.
    #[test]
    fn test_rclone_token_to_aeroftp_full_conversion() {
        let blob = r#"{
            "access_token": "ya29.a0AfH6SM",
            "token_type": "Bearer",
            "refresh_token": "1//04abcdef",
            "expiry": "2030-01-01T12:00:00Z"
        }"#;
        let aero = rclone_token_to_aeroftp(blob).expect("blob should convert");
        let parsed: serde_json::Value = serde_json::from_str(&aero).unwrap();
        assert_eq!(parsed["access_token"], "ya29.a0AfH6SM");
        assert_eq!(parsed["refresh_token"], "1//04abcdef");
        assert_eq!(parsed["token_type"], "Bearer");
        // 2030-01-01T12:00:00Z == 1893499200
        assert_eq!(parsed["expires_at"].as_i64().unwrap(), 1893499200);
        assert!(parsed["scopes"].is_array());
    }

    /// A blob without `access_token` is unusable: the importer must skip it
    /// rather than write a half-formed record into the destination vault.
    #[test]
    fn test_rclone_token_to_aeroftp_rejects_missing_access_token() {
        let blob = r#"{"refresh_token": "r", "expiry": "2030-01-01T00:00:00Z"}"#;
        assert!(rclone_token_to_aeroftp(blob).is_none());
    }

    /// A blob with an empty refresh_token serialises with `refresh_token:
    /// null` so the destination vault treats the entry as a refreshless
    /// session rather than trying to use the empty string as a refresh
    /// token.
    #[test]
    fn test_rclone_token_to_aeroftp_normalises_empty_refresh() {
        let blob =
            r#"{"access_token": "a", "refresh_token": "", "expiry": "2030-01-01T00:00:00Z"}"#;
        let aero = rclone_token_to_aeroftp(blob).expect("blob should convert");
        let parsed: serde_json::Value = serde_json::from_str(&aero).unwrap();
        assert!(parsed["refresh_token"].is_null());
    }

    /// Issue #214: an rclone Google Drive remote that carries `token = {...}`
    /// produces a `MappedProfile` with the converted OAuth blob ready for
    /// vault-side storage under `oauth_google_<profile_id>`.
    #[test]
    fn test_map_drive_extracts_oauth_token() {
        let mut remote = HashMap::new();
        remote.insert("type".into(), "drive".into());
        remote.insert(
            "token".into(),
            r#"{"access_token":"abc","token_type":"Bearer","refresh_token":"r","expiry":"2030-01-01T00:00:00Z"}"#
                .into(),
        );
        let mapped = map_remote("my-drive", &remote, None, ImportSourceKind::RcloneFile)
            .expect("should map drive");
        assert_eq!(mapped.protocol, "googledrive");
        let oauth_json = mapped.oauth_token.expect("token must be propagated");
        let parsed: serde_json::Value = serde_json::from_str(&oauth_json).unwrap();
        assert_eq!(parsed["access_token"], "abc");
        assert_eq!(parsed["refresh_token"], "r");
    }

    /// Issue #214: rclone Jotta remotes encode the refresh token inside the
    /// same `token = {...}` shape. The importer reshapes it to the local
    /// persistence layout (refresh_token / token_endpoint / username) so the
    /// destination provider reconnects without burning the single-use login
    /// token.
    #[test]
    fn test_map_jottacloud_extracts_refresh_token() {
        let mut remote = HashMap::new();
        remote.insert("type".into(), "jottacloud".into());
        remote.insert("user".into(), "alice@example.com".into());
        remote.insert(
            "token".into(),
            r#"{"access_token":"a","refresh_token":"rotated"}"#.into(),
        );
        let mapped = map_remote("jotta", &remote, None, ImportSourceKind::RcloneFile)
            .expect("should map jotta");
        assert_eq!(mapped.protocol, "jottacloud");
        assert_eq!(mapped.username, "alice@example.com");
        let refresh_json = mapped.jotta_refresh.expect("refresh must be propagated");
        let parsed: serde_json::Value = serde_json::from_str(&refresh_json).unwrap();
        assert_eq!(parsed["refresh_token"], "rotated");
        assert_eq!(parsed["username"], "alice@example.com");
    }

    #[test]
    fn test_map_crypt_overlay_on_base_remote() {
        let mut sections: HashMap<String, RcloneRemote> = HashMap::new();

        let mut base = HashMap::new();
        base.insert("type".into(), "sftp".into());
        base.insert("host".into(), "192.168.1.10".into());
        base.insert("port".into(), "22".into());
        base.insert("user".into(), "admin".into());
        sections.insert("mynas".into(), base);

        let mut crypt = HashMap::new();
        crypt.insert("type".into(), "crypt".into());
        crypt.insert("remote".into(), "mynas:/encrypted".into());
        // `rclone obscure topsecret` and `rclone obscure saltsecret` (rclone
        // v1.75.1): rclone refuses a crypt remote whose passwords are not
        // obscured ("is it obscured?"), so plain text here is not a config
        // rclone could have written.
        crypt.insert(
            "password".into(),
            "I0foQLrVcrxA3fTR32MLs51K2uCFdW1sgw".into(),
        );
        crypt.insert(
            "password2".into(),
            "R7Q09CWMcogQNXenlf7eB09NfisKl3wFr9k".into(),
        );
        crypt.insert("filename_encryption".into(), "standard".into());
        crypt.insert("directory_name_encryption".into(), "true".into());

        let mapped = map_crypt_remote(
            "mycrypt",
            &crypt,
            &sections,
            None,
            ImportSourceKind::RcloneFile,
        )
        .expect("should map crypt")
        .0;
        assert_eq!(mapped.protocol, "sftp");
        assert_eq!(mapped.host, "192.168.1.10");
        assert_eq!(mapped.initial_path.as_deref(), Some("/encrypted"));

        let opts = mapped.options.expect("options should exist");
        let obj = opts.as_object().expect("options must be object");
        assert_eq!(
            obj.get("rcloneCryptEnabled").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            obj.get("rcloneCryptRemote").and_then(|v| v.as_str()),
            Some("mynas:/encrypted")
        );
        assert_eq!(
            obj.get("rcloneCryptPassword").and_then(|v| v.as_str()),
            Some("topsecret")
        );
        assert_eq!(
            obj.get("rcloneCryptPassword2").and_then(|v| v.as_str()),
            Some("saltsecret")
        );
        assert_eq!(
            obj.get("rcloneCryptFilenameEncryption")
                .and_then(|v| v.as_str()),
            Some("standard")
        );
        assert_eq!(
            obj.get("rcloneCryptDirectoryNameEncryption")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn test_reveal_obscured_password() {
        // Generated with: rclone obscure "testpassword123"
        let obscured = "LZ9RxVK9L7SryViTF1LcFaIhT4Pe_wQkOD3Gud9FnQ";
        let revealed = reveal_obscured(obscured).expect("should reveal password");
        assert_eq!(revealed, "testpassword123");
    }

    #[test]
    fn test_reveal_empty_returns_error() {
        assert!(reveal_obscured("").is_err() || reveal_obscured("short").is_err());
    }

    #[test]
    fn test_full_import() {
        use std::io::Write;
        let conf = r#"
[my-nas]
type = sftp
host = 192.168.1.100
port = 22
user = admin
pass = LZ9RxVK9L7SryViTF1LcFaIhT4Pe_wQkOD3Gud9FnQ

[gdrive]
type = drive
token = {"access_token":"fake"}

[unsupported-thing]
type = fichier
"#;
        let tmp = std::env::temp_dir().join("aeroftp-test-rclone.conf");
        {
            let mut f = std::fs::File::create(&tmp).unwrap();
            f.write_all(conf.as_bytes()).unwrap();
        }
        let result = import_rclone(&tmp).expect("should parse");
        std::fs::remove_file(&tmp).ok();

        assert_eq!(result.total_remotes, 3);
        assert_eq!(result.servers.len(), 2); // sftp + drive
        assert_eq!(result.skipped.len(), 1); // fichier

        // Verify SFTP mapping
        let sftp = result
            .servers
            .iter()
            .find(|s| s.protocol.as_deref() == Some("sftp"))
            .unwrap();
        assert_eq!(sftp.host, "192.168.1.100");
        assert_eq!(sftp.port, 22);
        assert_eq!(sftp.username, "admin");
        assert_eq!(sftp.credential.as_deref(), Some("testpassword123"));

        // Verify Google Drive mapping (no credential, OAuth)
        let gdrive = result
            .servers
            .iter()
            .find(|s| s.protocol.as_deref() == Some("googledrive"))
            .unwrap();
        assert!(gdrive.credential.is_none());

        // Verify skipped
        assert_eq!(result.skipped[0].rclone_type, "fichier");
    }

    #[test]
    fn test_import_s3_other_provider_refines_via_endpoint() {
        use std::io::Write;
        let conf = r#"
[filebase]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.filebase.io
region = auto
bucket = aero-base

[plain-custom]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.example-unknown.com

[tigris]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://t3.storage.dev
region = auto
force_path_style = false
bucket = aero-tigris

[tigris-no-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://t3.storage.dev

[tigris-blank-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://fly.storage.tigris.dev
region =

[filebase-no-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.filebase.io
"#;
        let tmp = std::env::temp_dir().join("aeroftp-test-rclone-s3-refine.conf");
        {
            let mut f = std::fs::File::create(&tmp).unwrap();
            f.write_all(conf.as_bytes()).unwrap();
        }
        let result = import_rclone(&tmp).expect("should parse");
        std::fs::remove_file(&tmp).ok();

        let fb = result
            .servers
            .iter()
            .find(|s| s.name == "filebase")
            .expect("filebase remote");
        assert_eq!(fb.provider_id.as_deref(), Some("filebase"));
        let opts = fb.options.as_ref().expect("options");
        assert_eq!(
            opts.get("bucket").and_then(|v| v.as_str()),
            Some("aero-base")
        );

        let tg = result
            .servers
            .iter()
            .find(|s| s.name == "tigris")
            .expect("tigris remote");
        assert_eq!(tg.provider_id.as_deref(), Some("tigris"));
        assert_eq!(
            tg.options
                .as_ref()
                .and_then(|o| o.get("pathStyle"))
                .and_then(|v| v.as_bool()),
            Some(false)
        );

        // No region, or a blank one, is `auto` on Tigris and stays `us-east-1`
        // on every other S3.
        let region_of = |name: &str| {
            result
                .servers
                .iter()
                .find(|s| s.name == name)
                .and_then(|s| s.options.as_ref())
                .and_then(|o| o.get("region"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        assert_eq!(region_of("tigris-no-region").as_deref(), Some("auto"));
        assert_eq!(region_of("tigris-blank-region").as_deref(), Some("auto"));
        assert_eq!(region_of("tigris").as_deref(), Some("auto"));
        assert_eq!(
            region_of("filebase-no-region").as_deref(),
            Some("us-east-1")
        );

        // Unknown endpoints must stay generic.
        let plain = result
            .servers
            .iter()
            .find(|s| s.name == "plain-custom")
            .expect("plain-custom remote");
        assert_eq!(plain.provider_id.as_deref(), Some("custom-s3"));
    }

    #[test]
    fn test_import_rclone_coritan_remote_takes_the_region_of_its_endpoint() {
        use std::io::Write;
        // rclone has no Coritan token: the remote is `Other` with the endpoint
        // and its port. The host map names the preset, and a missing or blank
        // region is read from the endpoint, never left at `us-east-1`.
        let conf = r#"
[coritan-no-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.sin.coritan.com:7337
force_path_style = true

[coritan-blank-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = s3.bom.coritan.com:7337
region =

[coritan-stored-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.lhr.coritan.com:7337
region = custom-stored
"#;
        let tmp = std::env::temp_dir().join("aeroftp-test-rclone-coritan.conf");
        {
            let mut f = std::fs::File::create(&tmp).unwrap();
            f.write_all(conf.as_bytes()).unwrap();
        }
        let result = import_rclone(&tmp).expect("should parse");
        std::fs::remove_file(&tmp).ok();
        for (name, region) in [
            ("coritan-no-region", "sin"),
            ("coritan-blank-region", "bom"),
            // A stored region that differs from the endpoint's survives.
            ("coritan-stored-region", "custom-stored"),
        ] {
            let server = result
                .servers
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} remote"));
            assert_eq!(server.provider_id.as_deref(), Some("coritan"), "{name}");
            let options = server.options.as_ref().expect("options");
            assert_eq!(
                options.get("region").and_then(|v| v.as_str()),
                Some(region),
                "{name}"
            );
            assert_eq!(
                options.get("pathStyle").and_then(|v| v.as_bool()),
                Some(true),
                "{name}"
            );
        }
    }

    /// A Coritan remote whose endpoint scheme is written in capitals keeps
    /// one scheme, its authority, the port, the preset and the region across
    /// import, export and import, and a stored virtual-host addressing choice
    /// survives the export, where rclone's default would turn it path-style.
    #[test]
    fn a_coritan_remote_round_trips_with_its_scheme_and_addressing() {
        let conf = "[upper]\ntype = s3\nprovider = Other\naccess_key_id = AK\n\
                    secret_access_key = SK\nendpoint = HTTPS://S3.IAD.CORITAN.COM:7337\n\n\
                    [vhost]\ntype = s3\nprovider = Other\naccess_key_id = AK\n\
                    secret_access_key = SK\nendpoint = https://s3.fra.coritan.com:7337\n\
                    force_path_style = false\n";
        let import = |conf: &str, tag: &str| {
            let path = tmp_write(
                conf,
                &format!("aeroftp-test-coritan-{tag}-{}.conf", std::process::id()),
            );
            let result = import_rclone(&path).expect("import");
            std::fs::remove_file(&path).ok();
            result
        };
        let first = import(conf, "first");
        let servers: Vec<RcloneExportServer> = first
            .servers
            .iter()
            .map(|s| RcloneExportServer {
                id: s.name.clone(),
                name: s.name.clone(),
                host: s.host.clone(),
                port: s.port,
                username: s.username.clone(),
                protocol: s.protocol.clone(),
                options: s.options.clone(),
                provider_id: s.provider_id.clone(),
            })
            .collect();
        let upper_in = first
            .servers
            .iter()
            .find(|s| s.name == "upper")
            .expect("upper");
        assert_eq!(
            upper_in.options.as_ref().and_then(|o| o.get("endpoint")),
            Some(&serde_json::json!("https://S3.IAD.CORITAN.COM:7337"))
        );
        let (_, exported) = export_to_string(&servers, "coritan-round-trip");
        let upper = section_of(&exported, "upper");
        assert!(
            upper.contains("endpoint = https://S3.IAD.CORITAN.COM:7337\n"),
            "{exported}"
        );
        assert!(!exported.contains("https://HTTPS://"), "{exported}");
        assert!(
            section_of(&exported, "vhost").contains("force_path_style = false\n"),
            "{exported}"
        );
        let second = import(&exported, "second");
        for (name, region, path_style) in [("upper", "iad", true), ("vhost", "fra", false)] {
            let back = second.servers.iter().find(|s| s.name == name).expect(name);
            assert_eq!(back.provider_id.as_deref(), Some("coritan"), "{name}");
            let options = back.options.as_ref().expect("options");
            assert_eq!(
                options.get("region").and_then(|v| v.as_str()),
                Some(region),
                "{name}"
            );
            assert_eq!(
                options.get("pathStyle").and_then(|v| v.as_bool()),
                Some(path_style),
                "{name}"
            );
            assert!(
                back.port == 7337 && !back.host.contains(':'),
                "{name}: {}",
                back.host
            );
            assert!(
                !back.host.to_ascii_lowercase().starts_with("https"),
                "{name}: {}",
                back.host
            );
        }
    }

    #[test]
    fn test_import_rclone_b1_s3_remotes_take_the_region_of_their_endpoint_or_preset() {
        use std::io::Write;
        // Only Scaleway has an rclone token; the other five remotes are
        // `Other` with the endpoint, and the host map names the preset. A
        // missing or blank region is read from the endpoint when the
        // preset's template names one, else from the preset's default,
        // never left at a blind `us-east-1`.
        let conf = r#"
[dosya-no-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://api.dosya.dev/s3
force_path_style = true

[dosya-blank-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://api.dosya.dev/s3
region =

[strg-no-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.us-east-1.strg.net

[strg-blank-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.eu-central-1.strg.net
region =

[telnyx-no-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://ap-southeast-1.telnyxcloudstorage.com

[telnyx-blank-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://us-central-1.telnyxcloudstorage.com
region =

[edge-storage-no-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://storage.edge.network

[altare-u3-blank-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://u3.altare.global
region =

[scaleway-no-region]
type = s3
provider = Scaleway
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.nl-ams.scw.cloud

[scaleway-blank-region]
type = s3
provider = Scaleway
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.fr-par.scw.cloud
region =

[scaleway-apex-endpoint]
type = s3
provider = Scaleway
access_key_id = AK
secret_access_key = SK
endpoint = https://scw.cloud
region =

[scaleway-stored-region]
type = s3
provider = Scaleway
access_key_id = AK
secret_access_key = SK
endpoint = https://s3.fr-par.scw.cloud
region = pl-waw

[akamai-no-region]
type = s3
provider = Linode
access_key_id = AK
secret_access_key = SK
endpoint = fr-par-1.linodeobjects.com

[akamai-other-blank-region]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://de-fra-1.linodeobjects.com
region =
"#;
        let tmp = std::env::temp_dir().join("aeroftp-test-rclone-b1-s3.conf");
        {
            let mut f = std::fs::File::create(&tmp).unwrap();
            f.write_all(conf.as_bytes()).unwrap();
        }
        let result = import_rclone(&tmp).expect("should parse");
        std::fs::remove_file(&tmp).ok();
        for (name, preset, region) in [
            ("dosya-no-region", "dosya-s3", "us-east-1"),
            ("dosya-blank-region", "dosya-s3", "us-east-1"),
            // The template names the region: the endpoint's label wins.
            ("strg-no-region", "strg", "us-east-1"),
            ("strg-blank-region", "strg", "eu-central-1"),
            ("telnyx-no-region", "telnyx", "ap-southeast-1"),
            ("telnyx-blank-region", "telnyx", "us-central-1"),
            // Static presets have no template: the manifest default.
            ("edge-storage-no-region", "edge-storage", "us-east-1"),
            ("altare-u3-blank-region", "altare-u3", "auto"),
            ("scaleway-no-region", "scaleway", "nl-ams"),
            ("scaleway-blank-region", "scaleway", "fr-par"),
            // An endpoint the template does not parse falls back to the
            // preset's default, not to `us-east-1`.
            ("scaleway-apex-endpoint", "scaleway", "fr-par"),
            // A stored region that differs from the endpoint's survives.
            ("scaleway-stored-region", "scaleway", "pl-waw"),
            // Akamai's own rclone guide says `Other` and an empty region.
            ("akamai-no-region", "linode-object-storage", "fr-par-1"),
            (
                "akamai-other-blank-region",
                "linode-object-storage",
                "de-fra-1",
            ),
        ] {
            let server = result
                .servers
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} remote"));
            assert_eq!(server.provider_id.as_deref(), Some(preset), "{name}");
            let options = server.options.as_ref().expect("options");
            assert_eq!(
                options.get("region").and_then(|v| v.as_str()),
                Some(region),
                "{name}"
            );
            assert_eq!(
                options.get("pathStyle").and_then(|v| v.as_bool()),
                Some(true),
                "{name}"
            );
        }
    }

    #[test]
    fn test_export_b1_s3_presets_write_their_token_endpoint_region_and_path_style() {
        // Preset defaults only: the endpoint, the region and path-style
        // come from the manifest, said out loud so rclone does not fall
        // back to its `us-east-1` and virtual-host defaults.
        let export = |preset: &str, options: serde_json::Value| {
            let servers = vec![RcloneExportServer {
                id: preset.into(),
                name: preset.into(),
                host: String::new(),
                port: 443,
                username: "AK".into(),
                protocol: Some("s3".into()),
                options: Some(options),
                provider_id: Some(preset.into()),
            }];
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rclone.conf");
            export_rclone(&servers, &HashMap::new(), &path).unwrap();
            std::fs::read_to_string(path).unwrap()
        };
        for (preset, token, endpoint, region) in [
            ("dosya-s3", "Other", "https://api.dosya.dev/s3", "us-east-1"),
            (
                "strg",
                "Other",
                "https://s3.eu-central-1.strg.net",
                "eu-central-1",
            ),
            (
                "telnyx",
                "Other",
                "https://us-central-1.telnyxcloudstorage.com",
                "us-central-1",
            ),
            (
                "edge-storage",
                "Other",
                "https://storage.edge.network",
                "us-east-1",
            ),
            ("altare-u3", "Other", "https://u3.altare.global", "auto"),
            (
                "scaleway",
                "Scaleway",
                "https://s3.fr-par.scw.cloud",
                "fr-par",
            ),
            (
                "linode-object-storage",
                "Linode",
                "https://us-iad-18.linodeobjects.com",
                "us-iad-18",
            ),
        ] {
            let conf = export(preset, serde_json::json!({ "bucket": "photos" }));
            let section = section_of(&conf, preset);
            assert!(
                section.contains(&format!("provider = {token}\n")),
                "{preset}:\n{section}"
            );
            assert!(
                section.contains(&format!("endpoint = {endpoint}\n")),
                "{preset}:\n{section}"
            );
            assert!(
                section.contains(&format!("region = {region}\n")),
                "{preset}:\n{section}"
            );
            assert!(
                section.contains("force_path_style = true\n"),
                "{preset}:\n{section}"
            );
            assert_eq!(
                section.matches("region = ").count(),
                1,
                "{preset}:\n{section}"
            );
        }
        // no_check_bucket for the three whose keys cannot create buckets
        // (or that ask for it), and never for the others.
        for preset in ["dosya-s3", "strg", "altare-u3"] {
            let conf = export(preset, serde_json::json!({ "bucket": "photos" }));
            assert!(
                section_of(&conf, preset).contains("no_check_bucket = true\n"),
                "{preset}:\n{conf}"
            );
        }
        for preset in [
            "telnyx",
            "edge-storage",
            "scaleway",
            "linode-object-storage",
        ] {
            let conf = export(preset, serde_json::json!({ "bucket": "photos" }));
            assert!(
                !section_of(&conf, preset).contains("no_check_bucket"),
                "{preset}:\n{conf}"
            );
        }
        // sign_accept_encoding only for Dosya, whose gateway rewrites the
        // header.
        let conf = export("dosya-s3", serde_json::json!({ "bucket": "photos" }));
        assert!(
            section_of(&conf, "dosya-s3").contains("sign_accept_encoding = false\n"),
            "{conf}"
        );
        let conf = export("strg", serde_json::json!({ "bucket": "photos" }));
        assert!(
            !section_of(&conf, "strg").contains("sign_accept_encoding"),
            "{conf}"
        );
        // A stored region wins and is written once, and the endpoint
        // follows it through the template.
        let conf = export(
            "strg",
            serde_json::json!({ "bucket": "photos", "region": "us-east-1" }),
        );
        let section = section_of(&conf, "strg");
        assert!(section.contains("region = us-east-1\n"), "{section}");
        assert!(
            section.contains("endpoint = https://s3.us-east-1.strg.net\n"),
            "{section}"
        );
        assert_eq!(section.matches("region = ").count(), 1, "{section}");
        // An Akamai profile 4.3.1 imported without a region holds `us-east-1`
        // (Newark) next to its real endpoint: the endpoint's region is written.
        let conf = export(
            "linode-object-storage",
            serde_json::json!({
                "bucket": "photos",
                "region": "us-east-1",
                "endpoint": "https://de-fra-1.linodeobjects.com",
            }),
        );
        let section = section_of(&conf, "linode-object-storage");
        assert!(section.contains("region = de-fra-1\n"), "{section}");
        assert!(
            section.contains("endpoint = https://de-fra-1.linodeobjects.com\n"),
            "{section}"
        );
        assert_eq!(section.matches("region = ").count(), 1, "{section}");
        // A blank stored region is no region: the preset's value is written.
        let conf = export(
            "telnyx",
            serde_json::json!({ "bucket": "photos", "region": "  " }),
        );
        let section = section_of(&conf, "telnyx");
        assert!(section.contains("region = us-central-1\n"), "{section}");
        assert_eq!(section.matches("region = ").count(), 1, "{section}");
        // A mismatched stored region cannot win over the endpoint's signing
        // label: the connect path signs with the label, and so must rclone.
        let servers = vec![RcloneExportServer {
            id: "telnyx".into(),
            name: "telnyx".into(),
            host: "https://us-central-1.telnyxcloudstorage.com".into(),
            port: 443,
            username: "AK".into(),
            protocol: Some("s3".into()),
            options: Some(serde_json::json!({ "bucket": "photos", "region": "eu-central-1" })),
            provider_id: Some("telnyx".into()),
        }];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        export_rclone(&servers, &HashMap::new(), &path).unwrap();
        let conf = std::fs::read_to_string(path).unwrap();
        let section = section_of(&conf, "telnyx");
        assert!(
            section.contains("endpoint = https://us-central-1.telnyxcloudstorage.com\n"),
            "{section}"
        );
        assert!(section.contains("region = us-central-1\n"), "{section}");
        assert_eq!(section.matches("region = ").count(), 1, "{section}");
        // A stored addressing choice wins; `false` is written once, by the
        // general rule, not twice.
        let conf = export(
            "telnyx",
            serde_json::json!({ "bucket": "photos", "pathStyle": false }),
        );
        let section = section_of(&conf, "telnyx");
        assert!(section.contains("force_path_style = false\n"), "{section}");
        assert_eq!(
            section.matches("force_path_style = ").count(),
            1,
            "{section}"
        );
    }

    /// rclone uploads as the app does where a vendor takes less than its
    /// defaults: by the endpoint, so a Custom S3 profile is covered too.
    #[test]
    fn an_exported_s3_remote_keeps_the_upload_limits_of_its_vendor() {
        let section = |provider_id: &str, endpoint: &str| {
            let servers = vec![RcloneExportServer {
                id: "s".into(),
                name: "s".into(),
                host: endpoint.into(),
                port: 443,
                username: "AK".into(),
                protocol: Some("s3".into()),
                options: Some(serde_json::json!({ "bucket": "photos" })),
                provider_id: Some(provider_id.into()),
            }];
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rclone.conf");
            export_rclone(&servers, &HashMap::new(), &path).unwrap();
            std::fs::read_to_string(path).unwrap()
        };
        for id in ["dosya-s3", "custom-s3"] {
            let conf = section(id, "https://api.dosya.dev/s3");
            assert!(conf.contains("upload_cutoff = 64Mi\n"), "{conf}");
            assert!(conf.contains("chunk_size = 16Mi\n"), "{conf}");
            assert!(conf.contains("sign_accept_encoding = false\n"), "{conf}");
            assert!(conf.contains("no_check_bucket = true\n"), "{conf}");
            assert!(conf.contains("region = "), "{conf}");
        }
        for id in ["telnyx", "custom-s3"] {
            let conf = section(id, "https://eu-central-1.telnyxcloudstorage.com");
            assert!(conf.contains("upload_cutoff = 5Gi\n"), "{conf}");
            assert!(conf.contains("use_multipart_uploads = false\n"), "{conf}");
            assert!(conf.contains("region = eu-central-1\n"), "{conf}");
            // The other regions have multipart, and rclone's defaults fit.
            let conf = section(id, "https://us-central-1.telnyxcloudstorage.com");
            assert!(!conf.contains("upload_cutoff"), "{conf}");
            assert!(!conf.contains("use_multipart_uploads"), "{conf}");
        }
        let conf = section("custom-s3", "https://s3.example.com");
        assert!(!conf.contains("upload_cutoff"), "{conf}");
        assert!(!conf.contains("region = "), "{conf}");
    }

    /// STRG on its `.com` domain: the endpoint names the region, which an
    /// import without one stores and an export writes back.
    #[test]
    fn a_strg_com_endpoint_gives_its_region_on_import_and_export() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.conf");
        std::fs::write(
            &path,
            "[strg]\ntype = s3\nprovider = Other\naccess_key_id = AK\n\
             secret_access_key = SK\nendpoint = https://s3.us-east-1.strg.com\n",
        )
        .unwrap();
        let imported = import_rclone(&path).unwrap().servers.remove(0);
        assert_eq!(imported.provider_id.as_deref(), Some("strg"));
        assert_eq!(imported.options.as_ref().unwrap()["region"], "us-east-1");

        // Exported with a stored region that is not the endpoint's.
        let servers = vec![RcloneExportServer {
            id: "s".into(),
            name: "s".into(),
            host: "https://s3.us-east-1.strg.com".into(),
            port: 443,
            username: "AK".into(),
            protocol: Some("s3".into()),
            options: Some(serde_json::json!({ "bucket": "b", "region": "eu-central-1" })),
            provider_id: Some("strg".into()),
        }];
        let out = dir.path().join("out.conf");
        export_rclone(&servers, &HashMap::new(), &out).unwrap();
        let conf = std::fs::read_to_string(out).unwrap();
        assert!(conf.contains("region = us-east-1\n"), "{conf}");
        assert!(!conf.contains("region = eu-central-1"), "{conf}");
    }

    /// A Dosya remote on the bare gateway names its workspace per command in
    /// rclone, and a profile cannot: the import says what to add.
    #[test]
    fn a_dosya_webdav_import_without_a_workspace_says_so() {
        for (url, warned) in [
            ("https://api.dosya.dev/webdav/", true),
            ("https://api.dosya.dev/webdav/ws_1/All/", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("in.conf");
            std::fs::write(
                &path,
                format!("[dosya]\ntype = webdav\nvendor = other\nurl = {url}\nuser = a\n"),
            )
            .unwrap();
            let result = import_rclone(&path).unwrap();
            assert_eq!(result.servers.len(), 1);
            let said = result
                .warnings
                .iter()
                .any(|w| w.reason.contains("/webdav/<workspace id or name>/All/"));
            assert_eq!(said, warned, "{url}");
        }
    }

    /// An alias, or the start folder of our own export (`<name>-path`, folded
    /// back), can name the workspace the address leaves out: then nothing is
    /// missing. One that names none keeps the warning.
    #[test]
    fn a_dosya_workspace_named_by_an_alias_is_not_missing() {
        let base = "[dosya]\ntype = webdav\nvendor = other\n\
                    url = https://api.dosya.dev/webdav/\nuser = a\n";
        let ours = "# Generated by AeroFTP 4.2.9\n";
        for (head, alias, target, warned) in [
            ("", "work", "dosya:ws_1/All", vec!["dosya"]),
            ("", "work", "dosya:mount", vec!["dosya", "work"]),
            (ours, "dosya-path", "dosya:ws_1/All", vec![]),
            (ours, "dosya-path", "dosya:mount", vec!["dosya"]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("in.conf");
            std::fs::write(
                &path,
                format!("{head}{base}\n[{alias}]\ntype = alias\nremote = {target}\n"),
            )
            .unwrap();
            let result = import_rclone(&path).unwrap();
            let mut said: Vec<&str> = result
                .warnings
                .iter()
                .filter(|w| w.reason.contains(DOSYA_WORKSPACE_MISSING))
                .map(|w| w.name.as_str())
                .collect();
            said.sort_unstable();
            assert_eq!(said, warned, "{head:?} {target}");
        }
    }

    /// A plain WebDAV preset exports as `vendor = other`, which names no
    /// preset; the url names it back on import, so the round trip returns
    /// the same preset id (a mailru-cloud profile came back as
    /// custom-webdav before the url mapper existed).
    fn assert_plain_webdav_preset_round_trip(id: &str, host: &str, url_line: &str, tag: &str) {
        let name = format!("dav-{tag}");
        let servers = vec![RcloneExportServer {
            id: name.clone(),
            name: name.clone(),
            host: host.to_string(),
            port: 443,
            username: "alice".to_string(),
            protocol: Some("webdav".to_string()),
            options: None,
            provider_id: Some(id.to_string()),
        }];
        let path = std::env::temp_dir().join(format!(
            "aeroftp-test-dav-round-trip-{}-{tag}.conf",
            std::process::id()
        ));
        export_rclone(&servers, &HashMap::new(), &path).expect("export");
        let conf = std::fs::read_to_string(&path).expect("read conf");
        assert!(conf.contains("vendor = other\n"), "{conf}");
        assert!(conf.contains(url_line), "{conf}");
        let result = import_rclone(&path).expect("import");
        std::fs::remove_file(&path).ok();
        let back = result
            .servers
            .iter()
            .find(|s| s.name == name)
            .expect("imported");
        assert_eq!(back.provider_id.as_deref(), Some(id), "{host}");
        assert_eq!(back.username, "alice", "{host}");
    }

    #[test]
    fn a_mailru_cloud_profile_round_trips_through_rclone_as_its_preset() {
        assert_plain_webdav_preset_round_trip(
            "mailru-cloud",
            "https://webdav.cloud.mail.ru",
            "url = https://webdav.cloud.mail.ru\n",
            "mailru",
        );
    }

    #[test]
    fn a_gmx_webdav_profile_round_trips_through_rclone_as_its_preset() {
        assert_plain_webdav_preset_round_trip(
            "gmx-webdav",
            "https://storage-file-eu.gmx.com",
            "url = https://storage-file-eu.gmx.com\n",
            "gmx",
        );
    }

    #[test]
    fn a_mailcom_webdav_profile_round_trips_through_rclone_as_its_preset() {
        assert_plain_webdav_preset_round_trip(
            "mailcom-webdav",
            "https://storage-file-us.mail.com",
            "url = https://storage-file-us.mail.com\n",
            "mailcom",
        );
    }

    #[test]
    fn a_dosya_webdav_profile_round_trips_through_rclone_as_its_preset() {
        // The url carries the /webdav path that names the preset apart from
        // the S3 endpoint on the same host.
        assert_plain_webdav_preset_round_trip(
            "dosya-webdav",
            "https://api.dosya.dev/webdav/",
            "url = https://api.dosya.dev/webdav/\n",
            "dosya-s3",
        );
    }

    #[test]
    fn test_import_rclone_fastly_remotes_keep_preset_region_and_path_style() {
        use std::io::Write;
        // rclone >= 1.74.0 writes `provider = Fastly`. Region and addressing may
        // be missing, blank or typed as strings; each must land on the preset
        // value, and the region must follow the endpoint label because Fastly
        // signs with it.
        let conf = r#"
[fastly-full]
type = s3
provider = Fastly
access_key_id = AK
secret_access_key = SK
endpoint = us-east.object.fastlystorage.app
region = us-east
force_path_style = true

[fastly-no-region]
type = s3
provider = Fastly
access_key_id = AK
secret_access_key = SK
endpoint = us-east-1.object.fastlystorage.app

[fastly-blank-region]
type = s3
provider = Fastly
access_key_id = AK
secret_access_key = SK
endpoint = https://eu-central.object.fastlystorage.app
region =

[fastly-region-only]
type = s3
provider = Fastly
access_key_id = AK
secret_access_key = SK
region = jp-central-1

[fastly-nothing]
type = s3
provider = Fastly
access_key_id = AK
secret_access_key = SK

[fastly-other]
type = s3
provider = Other
access_key_id = AK
secret_access_key = SK
endpoint = https://eu-west-1.object.fastlystorage.app

[fastly-path-style-off]
type = s3
provider = Fastly
access_key_id = AK
secret_access_key = SK
endpoint = eu-south-1.object.fastlystorage.app
force_path_style = false
"#;
        let tmp = std::env::temp_dir().join("aeroftp-test-rclone-fastly.conf");
        {
            let mut f = std::fs::File::create(&tmp).unwrap();
            f.write_all(conf.as_bytes()).unwrap();
        }
        let result = import_rclone(&tmp).expect("should parse");
        std::fs::remove_file(&tmp).ok();
        let server = |name: &str| {
            result
                .servers
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} remote"))
        };
        let region_of = |name: &str| {
            server(name)
                .options
                .as_ref()
                .and_then(|o| o.get("region"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        let path_style_of = |name: &str| {
            server(name)
                .options
                .as_ref()
                .and_then(|o| o.get("pathStyle"))
                .and_then(|v| v.as_bool())
        };
        for name in [
            "fastly-full",
            "fastly-no-region",
            "fastly-blank-region",
            "fastly-region-only",
            "fastly-nothing",
            "fastly-other",
            "fastly-path-style-off",
        ] {
            assert_eq!(
                server(name).provider_id.as_deref(),
                Some("fastly"),
                "{name}"
            );
        }
        assert_eq!(region_of("fastly-full").as_deref(), Some("us-east"));
        // us-east-1 is a different region from us-east: the label wins.
        assert_eq!(region_of("fastly-no-region").as_deref(), Some("us-east-1"));
        assert_eq!(
            region_of("fastly-blank-region").as_deref(),
            Some("eu-central")
        );
        assert_eq!(
            region_of("fastly-region-only").as_deref(),
            Some("jp-central-1")
        );
        assert_eq!(
            server("fastly-region-only").host,
            "jp-central-1.object.fastlystorage.app"
        );
        assert_eq!(region_of("fastly-nothing").as_deref(), Some("eu-central-1"));
        assert_eq!(
            server("fastly-nothing").host,
            "eu-central-1.object.fastlystorage.app"
        );
        assert_eq!(region_of("fastly-other").as_deref(), Some("eu-west-1"));
        for name in [
            "fastly-full",
            "fastly-no-region",
            "fastly-blank-region",
            "fastly-nothing",
        ] {
            assert_eq!(path_style_of(name), Some(true), "{name}");
        }
        // An explicit choice is kept.
        assert_eq!(path_style_of("fastly-path-style-off"), Some(false));
    }

    /// A WebDAV url whose query selects the collection with no path before
    /// it keeps that query through import, the connect's URL and export,
    /// also with credentials in the url (CodeRabbit 4579494998, Greptile
    /// 4579465417).
    #[test]
    fn a_webdav_root_url_with_a_query_keeps_it_from_import_to_connect_and_export() {
        for (url, user, base) in [
            (
                "https://dav.example.test?tenant=alice",
                "",
                "/?tenant=alice",
            ),
            (
                "https://bob:pw@dav.example.test?collection=team",
                "bob",
                "/?collection=team",
            ),
        ] {
            let imported = map_remote(
                "q",
                &RcloneRemote::from([
                    ("type".to_string(), "webdav".to_string()),
                    ("url".to_string(), parse_webdav_url_parts(url).sanitized_url),
                    ("user".to_string(), user.to_string()),
                ]),
                None,
                ImportSourceKind::Template,
            )
            .unwrap();
            let options = imported.options.clone().unwrap();
            assert_eq!(options["basePath"], base, "{url}");
            assert_eq!(imported.host, "dav.example.test", "{url}");
            // The connect's own URL names the root collection with the query.
            let mut extra = HashMap::new();
            extra.insert("base_path".to_string(), base.to_string());
            let config = crate::providers::ProviderConfig {
                name: "q".into(),
                provider_type: crate::providers::ProviderType::WebDav,
                host: imported.host.clone(),
                port: Some(imported.port as u16),
                username: Some(user.to_string()),
                password: None,
                initial_path: None,
                extra,
            };
            let connect =
                crate::providers::types::WebDavConfig::from_provider_config(&config).unwrap();
            assert_eq!(
                connect.url,
                format!("https://dav.example.test{base}"),
                "{url}"
            );
            // And the export writes it back.
            let servers = vec![RcloneExportServer {
                id: "q".into(),
                name: "q".into(),
                host: imported.host.clone(),
                port: imported.port,
                username: user.into(),
                protocol: Some("webdav".into()),
                options: Some(options),
                provider_id: None,
            }];
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rclone.conf");
            export_rclone(&servers, &HashMap::new(), &path).unwrap();
            let conf = std::fs::read_to_string(path).unwrap();
            assert!(
                conf.contains(&format!("url = https://dav.example.test{base}\n")),
                "{conf}"
            );
        }
    }

    /// `webdav://` and its sibling aliases name a scheme the import keeps
    /// without credentials in the url, so the export does not turn HTTP into
    /// HTTPS (CodeRabbit 4579495003).
    #[test]
    fn a_webdav_scheme_alias_without_userinfo_keeps_its_scheme() {
        for (url, scheme, exported) in [
            (
                "webdav://dav.example.test:8080/files",
                "http",
                "url = http://dav.example.test:8080/files",
            ),
            (
                "dav://dav.example.test:8080/files",
                "http",
                "url = http://dav.example.test:8080/files",
            ),
            (
                "webdavs://dav.example.test/files",
                "https",
                "url = https://dav.example.test/files",
            ),
        ] {
            let imported = map_remote(
                "s",
                &RcloneRemote::from([
                    ("type".to_string(), "webdav".to_string()),
                    ("url".to_string(), url.to_string()),
                ]),
                None,
                ImportSourceKind::Template,
            )
            .unwrap();
            let options = imported.options.clone().unwrap();
            assert_eq!(options["webdavScheme"], scheme, "{url}");
            let servers = vec![RcloneExportServer {
                id: "s".into(),
                name: "s".into(),
                host: imported.host.clone(),
                port: imported.port,
                username: String::new(),
                protocol: Some("webdav".into()),
                options: Some(options),
                provider_id: None,
            }];
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rclone.conf");
            export_rclone(&servers, &HashMap::new(), &path).unwrap();
            let conf = std::fs::read_to_string(path).unwrap();
            assert!(conf.contains(exported), "{url}: {conf}");
        }
    }

    #[test]
    fn test_export_fastly_s3_uses_the_provider_token_with_region_and_path_style() {
        let export = |options: serde_json::Value, host: &str| {
            let servers = vec![RcloneExportServer {
                id: "fastly".into(),
                name: "fastly".into(),
                host: host.into(),
                port: 443,
                username: "AKFASTLY".into(),
                protocol: Some("s3".into()),
                options: Some(options),
                provider_id: Some("fastly".into()),
            }];
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rclone.conf");
            export_rclone(&servers, &HashMap::new(), &path).unwrap();
            std::fs::read_to_string(path).unwrap()
        };

        // Preset defaults only: the endpoint and region come from the manifest.
        let conf = export(serde_json::json!({ "bucket": "photos" }), "");
        assert!(conf.contains("provider = Fastly\n"), "{conf}");
        assert!(
            conf.contains("endpoint = https://eu-central-1.object.fastlystorage.app\n"),
            "{conf}"
        );
        assert!(conf.contains("region = eu-central-1\n"), "{conf}");
        assert!(conf.contains("force_path_style = true\n"), "{conf}");
        assert_eq!(conf.matches("region = ").count(), 1, "{conf}");

        // A stored region is written once; the older regions stay themselves.
        let conf = export(
            serde_json::json!({ "bucket": "photos", "region": "us-east" }),
            "us-east.object.fastlystorage.app",
        );
        assert!(conf.contains("region = us-east\n"), "{conf}");
        assert!(
            conf.contains("endpoint = https://us-east.object.fastlystorage.app\n"),
            "{conf}"
        );
        assert_eq!(conf.matches("region = ").count(), 1, "{conf}");

        // A mismatched stored region cannot win over the endpoint's signing label.
        let conf = export(
            serde_json::json!({ "bucket": "photos", "region": "eu-central-1" }),
            "us-east.object.fastlystorage.app",
        );
        assert!(conf.contains("region = us-east\n"), "{conf}");
        assert!(!conf.contains("region = eu-central-1\n"), "{conf}");
        assert_eq!(conf.matches("region = ").count(), 1, "{conf}");

        // A blank region follows the endpoint label, not the generic default.
        for blank in ["", "   "] {
            let conf = export(
                serde_json::json!({ "bucket": "photos", "region": blank }),
                "eu-west-1.object.fastlystorage.app",
            );
            assert!(conf.contains("region = eu-west-1\n"), "{conf}");
            assert_eq!(conf.matches("region = ").count(), 1, "{conf}");
        }

        // No host and no endpoint with a blank region: the blank value must not
        // reach the template (it built `https://.object.fastlystorage.app`).
        for blank in ["", "   "] {
            let conf = export(
                serde_json::json!({ "bucket": "photos", "region": blank }),
                "",
            );
            assert!(
                conf.contains("endpoint = https://eu-central-1.object.fastlystorage.app\n"),
                "{blank:?}: {conf}"
            );
            assert!(!conf.contains("endpoint = https://.object"), "{conf}");
            assert!(conf.contains("region = eu-central-1\n"), "{conf}");
            assert_eq!(conf.matches("region = ").count(), 1, "{conf}");
        }

        // Addressing: typed as a bool or a string, a stored choice wins.
        for (stored, expected) in [
            (serde_json::json!(true), true),
            (serde_json::json!("true"), true),
            (serde_json::json!(" FALSE "), false),
        ] {
            let conf = export(
                serde_json::json!({ "bucket": "photos", "pathStyle": stored }),
                "",
            );
            assert!(
                conf.contains(&format!("force_path_style = {expected}\n")),
                "{stored}: {conf}"
            );
        }
    }

    #[test]
    fn test_export_stored_fastly_alias_exports_as_the_preset() {
        // A profile that stores the manifest alias must export like one that
        // stores `fastly`: the provider token, the region and the endpoint.
        let servers = vec![RcloneExportServer {
            id: "fastly-alias".into(),
            name: "fastly-alias".into(),
            host: "".into(),
            port: 443,
            username: "AKFASTLY".into(),
            protocol: Some("s3".into()),
            options: Some(serde_json::json!({ "bucket": "photos" })),
            provider_id: Some("fastly-object-storage".into()),
        }];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        export_rclone(&servers, &HashMap::new(), &path).unwrap();
        let conf = std::fs::read_to_string(path).unwrap();
        assert!(conf.contains("provider = Fastly\n"), "{conf}");
        assert!(conf.contains("region = eu-central-1\n"), "{conf}");
        assert!(
            conf.contains("endpoint = https://eu-central-1.object.fastlystorage.app\n"),
            "{conf}"
        );
        assert!(conf.contains("force_path_style = true\n"), "{conf}");
    }

    #[test]
    fn test_import_rclone_orders_remotes_alphabetically() {
        use std::io::Write;
        // Remotes deliberately listed out of order. parse_rclone_conf stores
        // them in a HashMap, so without an explicit sort the import surfaced
        // them in a randomized order. import_rclone must emit them sorted by
        // name, mirroring `rclone listremotes`.
        let conf = r#"
[zulu]
type = ftp
host = zulu.example.com
user = z

[mike]
type = ftp
host = mike.example.com
user = m

[alpha]
type = ftp
host = alpha.example.com
user = a

[tango]
type = ftp
host = tango.example.com
user = t
"#;
        let tmp = std::env::temp_dir().join("aeroftp-test-rclone-order.conf");
        {
            let mut f = std::fs::File::create(&tmp).unwrap();
            f.write_all(conf.as_bytes()).unwrap();
        }
        let result = import_rclone(&tmp).expect("should parse");
        std::fs::remove_file(&tmp).ok();

        let names: Vec<&str> = result.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "mike", "tango", "zulu"]);
    }

    #[test]
    fn test_obscure_reveal_roundtrip() {
        let passwords = [
            "hello",
            "p@ssw0rd!",
            "with spaces",
            "unicode: \u{00e9}\u{00f1}",
            "",
        ];
        for pw in &passwords {
            if pw.is_empty() {
                continue; // empty password has no meaningful obscure
            }
            let obscured = obscure_password(pw).expect("should obscure");
            let revealed = reveal_obscured(&obscured).expect("should reveal");
            assert_eq!(&revealed, pw, "roundtrip failed for: {}", pw);
        }
    }

    #[test]
    fn test_export_rclone() {
        let servers = vec![
            RcloneExportServer {
                id: "test-sftp".to_string(),
                name: "test-sftp".to_string(),
                host: "192.168.1.1".to_string(),
                port: 22,
                username: "admin".to_string(),
                protocol: Some("sftp".to_string()),
                options: None,
                provider_id: None,
            },
            RcloneExportServer {
                id: "my-s3".to_string(),
                name: "my-s3".to_string(),
                host: "s3.amazonaws.com".to_string(),
                port: 443,
                username: "AKIAEXAMPLE".to_string(),
                protocol: Some("s3".to_string()),
                options: Some(serde_json::json!({"region": "eu-west-1", "bucket": "mybucket"})),
                provider_id: Some("amazon-s3".to_string()),
            },
        ];
        let mut passwords = HashMap::new();
        passwords.insert("test-sftp".to_string(), "secret123".to_string());
        passwords.insert("my-s3".to_string(), "s3secret".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-rclone.conf");
        let exported = export_rclone(&servers, &passwords, &tmp)
            .expect("should export")
            .exported;
        // Two profiles; the pinned bucket adds its alias remote.
        assert_eq!(exported, 3);

        // Verify the exported file can be re-imported
        let result = import_rclone(&tmp).expect("should reimport");
        std::fs::remove_file(&tmp).ok();

        assert_eq!(result.servers.len(), 2);

        let sftp = result
            .servers
            .iter()
            .find(|s| s.name == "test-sftp")
            .unwrap();
        assert_eq!(sftp.protocol.as_deref(), Some("sftp"));
        assert_eq!(sftp.credential.as_deref(), Some("secret123"));

        let s3 = result.servers.iter().find(|s| s.name == "my-s3").unwrap();
        assert_eq!(s3.protocol.as_deref(), Some("s3"));
        assert_eq!(s3.credential.as_deref(), Some("s3secret"));
    }

    #[test]
    fn test_export_rclone_jottacloud_emits_refreshable_token() {
        // Jotta authenticates via an OIDC refresh blob, passed in through the
        // password slot in the shape AeroFTP persists. The exported remote must
        // carry a full oauth2 token (non-empty access_token placeholder +
        // refresh_token + past expiry) and `configVersion = 1`, otherwise
        // rclone rejects it ("outdated config" / "no refresh token").
        let servers = vec![RcloneExportServer {
            id: "Jotta".to_string(),
            name: "Jotta".to_string(),
            host: "jfs.jottacloud.com".to_string(),
            port: 443,
            username: "deviceuser".to_string(),
            protocol: Some("jottacloud".to_string()),
            options: None,
            provider_id: Some("jottacloud".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert(
            "Jotta".to_string(),
            r#"{"refresh_token":"rt-secret","token_endpoint":"https://id.jottacloud.com/auth/realms/jottacloud/protocol/openid-connect/token","username":"deviceuser"}"#
                .to_string(),
        );

        let tmp = std::env::temp_dir().join("aeroftp-test-export-rclone-jotta.conf");
        let exported = export_rclone(&servers, &passwords, &tmp)
            .expect("should export")
            .exported;
        assert_eq!(exported, 1);
        let content = std::fs::read_to_string(&tmp).expect("read export");
        std::fs::remove_file(&tmp).ok();

        assert!(content.contains("type = jottacloud"));
        assert!(content.contains("user = deviceuser"));
        assert!(content.contains("\"refresh_token\":\"rt-secret\""));
        assert!(content.contains("\"access_token\":\"expired\""));
        assert!(content.contains(
            "token_endpoint = https://id.jottacloud.com/auth/realms/jottacloud/protocol/openid-connect/token"
        ));
        assert!(content.contains("configVersion = 1"));
    }

    #[test]
    fn test_export_rclone_ftps_uses_explicit_tls_only() {
        // rclone treats `tls = true` as implicit FTPS and rejects it when
        // `explicit_tls = true` is also present. An explicit-TLS profile
        // (`tlsMode`, the key the GUI stores) must set only `explicit_tls`.
        let servers = vec![RcloneExportServer {
            id: "secure-ftp".to_string(),
            name: "secure-ftp".to_string(),
            host: "ftp.example.com".to_string(),
            port: 21,
            username: "alice".to_string(),
            protocol: Some("ftps".to_string()),
            options: Some(serde_json::json!({ "tlsMode": "explicit" })),
            provider_id: None,
        }];
        let mut passwords = HashMap::new();
        passwords.insert("secure-ftp".to_string(), "secret123".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-ftps.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("explicit_tls = true"),
            "explicit FTPS flag must be present:\n{conf}"
        );
        assert!(
            !conf.contains("\ntls = true\n"),
            "must not also enable implicit FTPS:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_ftp_tls_follows_the_connection_mode() {
        // The TLS the rclone remote uses is the TLS AeroFTP connects with: an
        // `ftp` profile with explicit TLS used to become a cleartext remote,
        // and an implicit `ftps` profile an explicit one.
        let mk = |name: &str, protocol: &str, mode: Option<&str>| RcloneExportServer {
            id: name.to_string(),
            name: name.to_string(),
            host: "ftp.example.com".to_string(),
            port: 21,
            username: "alice".to_string(),
            protocol: Some(protocol.to_string()),
            options: mode.map(|m| serde_json::json!({ "tlsMode": m })),
            provider_id: None,
        };
        let servers = vec![
            mk("ftp-explicit", "ftp", Some("explicit")),
            mk("ftps-default", "ftps", None),
            mk("ftp-plain", "ftp", None),
        ];
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-export-ftp-tls-{}.conf",
            crate::bridge_shared::uuid_v4()
        ));
        export_rclone(&servers, &HashMap::new(), &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();
        let section = |name: &str| {
            let start = conf.find(&format!("[{name}]")).expect(name);
            let rest = &conf[start + 1..];
            let end = rest
                .find("\n[")
                .map(|e| start + 1 + e)
                .unwrap_or(conf.len());
            conf[start..end].to_string()
        };
        assert!(
            section("ftp-explicit").contains("explicit_tls = true"),
            "{conf}"
        );
        // Same default as the connection: `ftps` without a mode is implicit.
        assert!(section("ftps-default").contains("\ntls = true"), "{conf}");
        assert!(!section("ftps-default").contains("explicit_tls"), "{conf}");
        assert!(!section("ftp-plain").contains("tls"), "{conf}");

        // Both TLS modes carry `disable_tls13`, and a cleartext remote carries
        // nothing. Measured against the lab vsftpd on 2026-09-19: without this
        // line rclone fails the transfer with `426 Failure reading network
        // stream`, because RFC 4217 section 10.2 wants the data connection to
        // resume the control connection's session and a TLS 1.3 ticket is
        // single-use. `providers::ftp::make_tls_connector` pins TLS 1.2 for the
        // same reason, so an export without this hands the user a remote that
        // this client already knows cannot work.
        assert!(
            section("ftp-explicit").contains("disable_tls13 = true"),
            "{conf}"
        );
        assert!(
            section("ftps-default").contains("disable_tls13 = true"),
            "{conf}"
        );
        assert!(!section("ftp-plain").contains("disable_tls13"), "{conf}");
    }

    #[test]
    fn test_export_rclone_sftp_pins_known_hosts_and_carries_start_folder() {
        // The exported SFTP remote must keep the profile's trust posture (host
        // key checked against ~/.ssh/known_hosts) and its starting folder,
        // which rclone can only express as an alias remote.
        let servers = vec![RcloneExportServer {
            id: "nas".to_string(),
            name: "nas".to_string(),
            host: "nas.example.test".to_string(),
            port: 2222,
            username: "nasuser".to_string(),
            protocol: Some("sftp".to_string()),
            options: Some(serde_json::json!({
                "initial_path": "/mnt/data/sync"
            })),
            provider_id: None,
        }];
        let mut passwords = HashMap::new();
        passwords.insert("nas".to_string(), "secret".to_string());
        let tmp = std::env::temp_dir().join("aeroftp-test-export-sftp-path-alias.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("known_hosts_file = ~/.ssh/known_hosts"),
            "sftp remote must validate host keys like the profile does:\n{conf}"
        );
        assert!(
            conf.contains("[nas-path]"),
            "expected start-folder alias:\n{conf}"
        );
        assert!(
            conf.contains("remote = nas:/mnt/data/sync"),
            "sftp alias keeps the absolute folder:\n{conf}"
        );
        // The alias is a section of its own, after the sftp section.
        let sftp_at = conf.find("[nas]").expect("sftp section");
        let alias_at = conf.find("[nas-path]").expect("alias section");
        assert!(alias_at > sftp_at);
    }

    /// rclone reads `remote = nas:/mnt/data ` as `nas:/mnt/data` (measured with
    /// rclone 1.75.2; a quoted value keeps its quotes): the alias would open
    /// another folder, so it is left out and the config says why.
    #[test]
    fn test_export_rclone_leaves_out_a_start_folder_that_ends_in_a_space() {
        let servers = vec![RcloneExportServer {
            id: "nas".to_string(),
            name: "nas".to_string(),
            host: "nas.example.test".to_string(),
            port: 22,
            username: "nasuser".to_string(),
            protocol: Some("sftp".to_string()),
            options: Some(serde_json::json!({ "initial_path": "/mnt/data " })),
            provider_id: None,
        }];
        let mut passwords = HashMap::new();
        passwords.insert("nas".to_string(), "secret".to_string());
        let tmp = std::env::temp_dir().join("aeroftp-test-export-sftp-path-trailing-space.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("[nas]"),
            "the remote itself is written:\n{conf}"
        );
        assert!(
            !conf.contains("[nas-path]"),
            "no alias to another folder:\n{conf}"
        );
        assert!(!conf.contains("remote = nas:/mnt/data"), "{conf}");
        assert!(
            conf.contains("# start-folder alias for 'nas' omitted: rclone's config cannot hold '/mnt/data ', whose name ends in a space"),
            "the config says why:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_scoped_crypt_wraps_the_start_folder_alias() {
        let servers = vec![RcloneExportServer {
            id: "nas".to_string(),
            name: "nas".to_string(),
            host: "nas.example.test".to_string(),
            port: 22,
            username: "u".to_string(),
            protocol: Some("sftp".to_string()),
            options: Some(serde_json::json!({
                "initial_path": "/team",
                "rcloneCryptEnabled": true,
                "rcloneCryptOverlayScope": "/vault",
                "rcloneCryptPassword": "pw"
            })),
            provider_id: None,
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-export-crypt-path-alias.conf");
        export_rclone(&servers, &HashMap::new(), &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();
        assert!(
            conf.contains("remote = nas-path:/vault") || conf.contains("remote = nas-path:vault"),
            "the crypt remote must wrap the start-folder alias, not the account root:\n{conf}"
        );
        assert!(
            !conf.contains("remote = nas:/vault"),
            "must not bypass the alias:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_https_url_omits_leftover_port_80_but_keeps_written_port() {
        let mk = |id: &str, host: &str, port: u32| RcloneExportServer {
            id: id.to_string(),
            name: id.to_string(),
            host: host.to_string(),
            port,
            username: "u".to_string(),
            protocol: Some("webdav".to_string()),
            options: None,
            provider_id: None,
        };
        let servers = vec![
            mk("h1", "https://h.test/dav", 80),
            mk("h2", "https://h.test:80/dav", 80),
        ];
        let tmp = std::env::temp_dir().join("aeroftp-test-export-https-leftover-80.conf");
        export_rclone(&servers, &HashMap::new(), &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();
        assert!(conf.contains("url = https://h.test/dav\n"), "{conf}");
        assert!(conf.contains("url = https://h.test:80/dav\n"), "{conf}");
    }

    #[test]
    fn test_export_rclone_webdav_alias_urls_export_as_http_urls_with_the_port() {
        let mk = |id: &str, host: &str, port: u32| RcloneExportServer {
            id: id.to_string(),
            name: id.to_string(),
            host: host.to_string(),
            port,
            username: "u".to_string(),
            protocol: Some("webdav".to_string()),
            options: None,
            provider_id: None,
        };
        let servers = vec![
            mk("w1", "webdavs://h.test/dav", 8443),
            mk("w2", "webdav://h.test/dav", 5005),
            mk("w3", "davs://h.test/dav", 443),
            mk("w4", "dav://h.test/dav", 80),
        ];
        let tmp = std::env::temp_dir().join("aeroftp-test-export-webdav-alias-schemes.conf");
        export_rclone(&servers, &HashMap::new(), &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();
        assert!(conf.contains("url = https://h.test:8443/dav"), "{conf}");
        assert!(conf.contains("url = http://h.test:5005/dav"), "{conf}");
        assert!(conf.contains("url = https://h.test/dav"), "{conf}");
        assert!(conf.contains("url = http://h.test/dav"), "{conf}");
        assert!(
            !conf.contains("webdavs://") && !conf.contains("davs://"),
            "{conf}"
        );
        assert!(
            !conf.contains("url = http://webdav://") && !conf.contains("url = https://webdav://"),
            "{conf}"
        );
    }

    #[test]
    fn test_export_rclone_root_folder_carries_no_alias_and_webdav_alias_is_relative() {
        let root = vec![RcloneExportServer {
            id: "plainftp".to_string(),
            name: "plainftp".to_string(),
            host: "ftp.example.test".to_string(),
            port: 21,
            username: "u".to_string(),
            protocol: Some("ftp".to_string()),
            options: Some(serde_json::json!({ "initial_path": "/" })),
            provider_id: None,
        }];
        let dav = vec![RcloneExportServer {
            id: "dav".to_string(),
            name: "dav".to_string(),
            host: "https://dav.example.test/".to_string(),
            port: 443,
            username: "u".to_string(),
            protocol: Some("webdav".to_string()),
            options: Some(serde_json::json!({ "initial_path": "/team/docs" })),
            provider_id: None,
        }];
        for (servers, tag) in [(root, "root"), (dav, "dav")] {
            let tmp = std::env::temp_dir().join(format!("aeroftp-test-export-path-{tag}.conf"));
            export_rclone(&servers, &HashMap::new(), &tmp).expect("should export");
            let conf = std::fs::read_to_string(&tmp).expect("read conf");
            std::fs::remove_file(&tmp).ok();
            if tag == "root" {
                assert!(
                    !conf.contains("type = alias"),
                    "a root start folder is the remote itself:\n{conf}"
                );
            } else {
                assert!(
                    conf.contains("remote = dav:team/docs"),
                    "webdav alias path is relative to the URL root:\n{conf}"
                );
            }
        }
    }

    #[test]
    fn test_export_rclone_s3_bucket_alias() {
        // F1 regression: a profile-pinned bucket must NOT be emitted as the
        // inert `bucket =` s3 key (silently ignored by rclone), but as an
        // `alias` remote that is bucket-relative, matching how the AeroFTP
        // S3 client writes keys.
        let servers = vec![RcloneExportServer {
            id: "minio".to_string(),
            name: "minio".to_string(),
            host: "s3.lab.example.test".to_string(),
            port: 443,
            username: "AKIAEXAMPLE".to_string(),
            protocol: Some("s3".to_string()),
            options: Some(serde_json::json!({
                "region": "us-east-1",
                "endpoint": "https://s3.lab.example.test",
                "bucket": "aeroftp-test"
            })),
            provider_id: Some("minio".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("minio".to_string(), "s3secret".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-s3-alias.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        // No inert bucket key in the s3 backend section.
        assert!(
            conf.contains("type = s3\ndirectory_markers = true\n"),
            "the S3 backend must recognize AeroFTP empty-directory markers"
        );
        assert!(
            !conf.contains("\nbucket = "),
            "must not emit the ignored s3 `bucket =` key:\n{conf}"
        );
        // Bucket-relative alias remote present and correct.
        assert!(
            conf.contains("[minio-aeroftp-test]"),
            "expected bucket alias section:\n{conf}"
        );
        assert!(
            conf.contains("type = alias"),
            "alias remote must be type=alias:\n{conf}"
        );
        assert!(
            conf.contains("remote = minio:aeroftp-test"),
            "alias must point at <remote>:<bucket>:\n{conf}"
        );

        // The alias section is not re-imported as a phantom server.
        let result = import_rclone(&tmp).unwrap_or_else(|_| {
            // file already removed; re-export to a fresh path for re-import
            let p = std::env::temp_dir().join("aeroftp-test-export-s3-alias2.conf");
            export_rclone(&servers, &passwords, &p).unwrap();
            let r = import_rclone(&p).unwrap();
            std::fs::remove_file(&p).ok();
            r
        });
        assert_eq!(result.servers.len(), 1, "alias must not become a server");
    }

    #[test]
    fn test_export_rclone_swift_key_is_plaintext() {
        // Bug (2026-06-07): swift `key` was emitted obscured, but rclone's
        // swift backend does NOT mark `key` as `IsPassword: true`, so it uses
        // the value verbatim. An obscured key was sent as the literal password
        // and authentication failed (HTTP 401). It must be emitted plain, like
        // S3 `secret_access_key` and Azure `key`. Verified against
        // `rclone config providers` (swift.key IsPassword = false).
        let servers = vec![RcloneExportServer {
            id: "blomp".to_string(),
            name: "blomp".to_string(),
            host: "authenticate.blomp.com".to_string(),
            port: 443,
            username: "user@example.com".to_string(),
            protocol: Some("swift".to_string()),
            options: Some(serde_json::json!({
                "endpoint": "https://authenticate.blomp.com",
                "tenant": "storage"
            })),
            provider_id: Some("blomp".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("blomp".to_string(), "148%BlomPass".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-swift.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("key = 148%BlomPass"),
            "swift key must be emitted plain, not obscured:\n{conf}"
        );
        // Round-trips back to the same plaintext on import.
        let p = std::env::temp_dir().join("aeroftp-test-export-swift2.conf");
        export_rclone(&servers, &passwords, &p).unwrap();
        let result = import_rclone(&p).unwrap();
        std::fs::remove_file(&p).ok();
        let swift = result
            .servers
            .iter()
            .find(|s| s.protocol.as_deref() == Some("swift"))
            .expect("swift server present");
        assert_eq!(
            swift.credential.as_deref(),
            Some("148%BlomPass"),
            "swift key must round-trip as plaintext"
        );
    }

    #[test]
    fn test_export_rclone_filen_roundtrip() {
        // #128: a Filen profile exports to rclone's `filen` backend as
        // `email` + obscured `password` + obscured `api_key`, and imports back
        // to the same account (password as the credential, api_key relocated
        // into options.filen_api_key for the vault).
        let servers = vec![RcloneExportServer {
            id: "filen-acct".to_string(),
            name: "filen-acct".to_string(),
            host: "filen.io".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("filen".to_string()),
            options: Some(serde_json::json!({ "filen_api_key": "secret-cli-key" })),
            provider_id: Some("filen".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("filen-acct".to_string(), "S3cr3tPass!".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-filen.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(conf.contains("type = filen"), "missing type:\n{conf}");
        assert!(
            conf.contains("email = me@example.com"),
            "missing email:\n{conf}"
        );
        assert!(
            conf.contains("password = ") && !conf.contains("password = S3cr3tPass!"),
            "password must be present and obscured:\n{conf}"
        );
        assert!(
            conf.contains("api_key = ") && !conf.contains("api_key = secret-cli-key"),
            "api_key must be present and obscured:\n{conf}"
        );

        let result = import_rclone(&tmp_write(&conf, "aeroftp-test-import-filen.conf")).unwrap();
        let filen = result
            .servers
            .iter()
            .find(|s| s.protocol.as_deref() == Some("filen"))
            .expect("filen server present");
        assert_eq!(filen.username, "me@example.com");
        assert_eq!(
            filen.credential.as_deref(),
            Some("S3cr3tPass!"),
            "password must round-trip"
        );
        assert_eq!(
            filen
                .options
                .as_ref()
                .and_then(|o| o.get("filen_api_key"))
                .and_then(|v| v.as_str()),
            Some("secret-cli-key"),
            "api_key must round-trip into options.filen_api_key"
        );
    }

    /// Export `servers` with `passwords` keyed by profile name, return the
    /// outcome and the file text.
    fn export_with_passwords(
        servers: &[RcloneExportServer],
        passwords: &[(&str, &str)],
        tag: &str,
    ) -> (RcloneExportOutcome, String) {
        let passwords: HashMap<String, String> = passwords
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-export-{}-{}.conf",
            tag,
            std::process::id()
        ));
        std::fs::remove_file(&tmp).ok();
        let outcome = export_rclone(servers, &passwords, &tmp).expect("export");
        // An export that wrote no remote leaves the destination as it was:
        // here, absent.
        let conf = if outcome.exported == 0 {
            assert!(
                !tmp.exists(),
                "an export of nothing wrote {}",
                tmp.display()
            );
            String::new()
        } else {
            std::fs::read_to_string(&tmp).expect("read export")
        };
        std::fs::remove_file(&tmp).ok();
        (outcome, conf)
    }

    /// The comment block directly above `[name]`, and the lines of that
    /// section up to the next blank line.
    fn notes_and_body<'a>(conf: &'a str, name: &str) -> (Vec<&'a str>, Vec<&'a str>) {
        let lines: Vec<&str> = conf.lines().collect();
        let header = format!("[{}]", name);
        let at = lines
            .iter()
            .position(|l| *l == header)
            .unwrap_or_else(|| panic!("no section {header}:\n{conf}"));
        let mut notes: Vec<&str> = lines[..at]
            .iter()
            .rev()
            .take_while(|l| l.starts_with('#'))
            .copied()
            .collect();
        notes.reverse();
        let body = lines[at + 1..]
            .iter()
            .take_while(|l| !l.trim().is_empty())
            .copied()
            .collect();
        (notes, body)
    }

    fn internxt_server(name: &str) -> RcloneExportServer {
        RcloneExportServer {
            id: name.to_string(),
            name: name.to_string(),
            host: "gateway.internxt.com".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("internxt".to_string()),
            options: None,
            provider_id: Some("internxt".to_string()),
        }
    }

    #[test]
    fn test_export_rclone_internxt_roundtrip() {
        // Internxt used to be refused as "not exportable", with help text that
        // called it OAuth. rclone's `internxt` backend takes the account email
        // and password, which is what AeroFTP holds.
        assert!(
            crate::bridge_shared::bridge_supported_protocols("rclone").contains(&"internxt"),
            "the CLI and the GUI export only what this list names"
        );
        let (outcome, conf) = export_with_passwords(
            &[internxt_server("internxt-acct")],
            &[("internxt-acct", "S3cr3tPass!")],
            "internxt",
        );

        assert_eq!(outcome.exported, 1, "{conf}");
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        let (notes, body) = notes_and_body(&conf, "internxt-acct");
        assert_eq!(body[0], "type = internxt", "{conf}");
        assert!(body.contains(&"email = me@example.com"), "{conf}");
        let pass_line = body
            .iter()
            .find_map(|l| l.strip_prefix("pass = "))
            .unwrap_or_else(|| panic!("missing pass:\n{conf}"));
        assert_ne!(pass_line, "S3cr3tPass!", "pass must be obscured");
        assert_eq!(reveal_obscured(pass_line).as_deref(), Ok("S3cr3tPass!"));
        // rclone refuses the remote until its own sign-in stores the mnemonic,
        // so the file names the command that does it, for this remote, and
        // says which plans rclone can sign in on at all.
        let notes = notes.join("\n");
        assert!(
            notes.contains("run `rclone config reconnect \"internxt-acct:\"` once before use"),
            "{conf}"
        );
        assert!(notes.contains("402"), "plan restriction missing:\n{conf}");

        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-import-internxt-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let internxt = result
            .servers
            .iter()
            .find(|s| s.protocol.as_deref() == Some("internxt"))
            .expect("internxt server present");
        assert_eq!(internxt.username, "me@example.com");
        assert_eq!(internxt.host, "gateway.internxt.com");
        assert_eq!(internxt.provider_id.as_deref(), Some("internxt"));
        assert_eq!(
            internxt.credential.as_deref(),
            Some("S3cr3tPass!"),
            "password must round-trip"
        );
        assert!(result.warnings.is_empty());
    }

    /// Exported without credentials (the GUI "Include credentials" switch
    /// off): `rclone config reconnect` would sign in with an empty password,
    /// since rclone's internxt Config does not ask for a missing one, so the
    /// file must point at the command that asks for it instead.
    #[test]
    fn test_export_rclone_internxt_without_password_says_how_to_set_it() {
        for passwords in [&[][..], &[("internxt-acct", "")][..]] {
            let (outcome, conf) = export_with_passwords(
                &[internxt_server("internxt-acct")],
                passwords,
                "internxt-nopass",
            );
            assert_eq!(outcome.exported, 1, "{conf}");
            let (notes, body) = notes_and_body(&conf, "internxt-acct");
            assert!(
                !body.iter().any(|l| l.starts_with("pass")),
                "no pass line without a password:\n{conf}"
            );
            let notes = notes.join("\n");
            assert!(notes.contains("no password was exported"), "{conf}");
            assert!(
                notes.contains("`rclone config update \"internxt-acct\" --all`"),
                "{conf}"
            );
            assert!(
                !notes.contains("config reconnect"),
                "a reconnect cannot work without a password:\n{conf}"
            );
        }
    }

    /// rclone accepts spaces in a remote name, so a command written into the
    /// file must keep the name one shell argument.
    #[test]
    fn test_export_rclone_quotes_a_remote_name_with_a_space() {
        let mut dropbox = export_server("My Dropbox", "dropbox", None);
        dropbox.provider_id = Some("dropbox".to_string());
        let (_, conf) = export_with_passwords(
            &[internxt_server("My Internxt"), dropbox],
            &[("My Internxt", "pw")],
            "internxt-space",
        );
        assert!(
            conf.contains("rclone config reconnect \"My Internxt:\""),
            "{conf}"
        );
        assert!(
            conf.contains("rclone config reconnect \"My Dropbox:\""),
            "{conf}"
        );
        assert!(!conf.contains("reconnect My "), "{conf}");
    }

    /// rclone keeps a comment with the section that FOLLOWS it: a comment
    /// left inside a section's body moves under the next remote the first
    /// time rclone rewrites the file (measured on rclone v1.75.1 with
    /// `rclone config update`). Every note about a remote (sign-in steps,
    /// missing credentials, a refused or password-less crypt overlay) therefore
    /// sits above that remote's header, and no body carries one.
    #[test]
    fn test_export_rclone_guidance_sits_above_its_own_section() {
        let servers = vec![
            internxt_server("internxt-acct"),
            export_server("drop", "dropbox", None),
            RcloneExportServer {
                username: "me@example.com".to_string(),
                ..export_server("filen-acct", "filen", None)
            },
            export_server("plain-ftp", "ftp", None),
            // A crypt overlay with no password: its own guidance.
            export_server(
                "sealed",
                "ftp",
                Some(serde_json::json!({ "rcloneCryptEnabled": true })),
            ),
            // A crypt overlay whose name is taken: refused, noted on its base.
            export_server(
                "nas",
                "ftp",
                Some(serde_json::json!({
                    "rcloneCryptEnabled": true,
                    "rcloneCryptOverlayName": "vault",
                    "rcloneCryptPassword": "pw",
                })),
            ),
            export_server("vault", "ftp", None),
        ];
        let (outcome, conf) = export_with_passwords(
            &servers,
            &[
                ("internxt-acct", "pw"),
                ("filen-acct", "pw"),
                ("plain-ftp", "pw"),
                ("sealed", "pw"),
                ("nas", "pw"),
                ("vault", "pw"),
            ],
            "guidance-above",
        );
        // Seven base remotes and the one crypt overlay that has a free name.
        assert_eq!(outcome.exported, 8, "{conf}");
        for (name, needle) in [
            (
                "internxt-acct",
                "rclone config reconnect \"internxt-acct:\"",
            ),
            ("drop", "rclone config reconnect \"drop:\""),
            ("filen-acct", "api_key required but unavailable"),
            ("sealed-crypt", "password required but unavailable"),
            ("nas", "crypt overlay for 'nas' not written"),
        ] {
            let (notes, body) = notes_and_body(&conf, name);
            assert!(
                notes.join("\n").contains(needle),
                "guidance for {name} is not directly above it:\n{conf}"
            );
            assert!(
                !body.iter().any(|l| l.starts_with('#')),
                "a comment inside {name}'s body would move on rewrite:\n{conf}"
            );
        }
        for name in ["plain-ftp", "sealed", "vault"] {
            let (notes, body) = notes_and_body(&conf, name);
            assert!(notes.is_empty(), "no stray guidance above {name}:\n{conf}");
            assert!(!body.iter().any(|l| l.starts_with('#')), "{conf}");
        }
    }

    /// When no name is left for an alias the export invents (a start folder,
    /// a pinned S3 bucket), the note saying so used to trail the remote's
    /// body, where rclone's next rewrite hands it to the following section.
    #[test]
    fn test_export_rclone_omitted_alias_note_sits_above_its_remote() {
        let mut servers = vec![
            export_server(
                "box",
                "sftp",
                Some(serde_json::json!({ "initial_path": "/data" })),
            ),
            export_server("store", "s3", Some(serde_json::json!({ "bucket": "b" }))),
        ];
        // Every name each alias could take is a real profile name, which a
        // generated name always yields to.
        for base in ["box-path", "store-b"] {
            servers.push(export_server(base, "ftp", None));
            for suffix in 2..=MAX_NAME_SUFFIX {
                servers.push(export_server(&format!("{base}-{suffix}"), "ftp", None));
            }
        }
        let (_, conf) = export_to_string(&servers, "alias-omitted");
        for (name, needle) in [
            ("box", "start-folder alias for 'box' omitted"),
            ("store", "bucket alias for 'store' omitted"),
        ] {
            let (notes, body) = notes_and_body(&conf, name);
            assert!(
                notes.join("\n").contains(needle),
                "'{needle}' is not directly above [{name}]"
            );
            assert!(!body.iter().any(|l| l.starts_with('#')), "[{name}] body");
        }
    }

    /// The `remote =` of every crypt section, in order.
    fn crypt_remotes(conf: &str) -> Vec<&str> {
        let lines: Vec<&str> = conf.lines().collect();
        lines
            .windows(2)
            .filter(|pair| pair[0] == "type = crypt")
            .filter_map(|pair| pair[1].strip_prefix("remote = "))
            .collect()
    }

    /// A crypt overlay's scope is relative to the folder its alias points at
    /// (the start folder, a pinned bucket). With that alias left out, the
    /// crypt wrapped the clear remote's root: `/vault` of the account, outside
    /// the folder. It wraps the clear remote at that folder, and is refused
    /// when rclone's config cannot hold the folder.
    #[test]
    fn test_export_rclone_crypt_wraps_the_folder_whose_alias_is_left_out() {
        let crypt = |initial: Option<&str>, scope: &str| {
            let mut options = serde_json::json!({
                "rcloneCryptEnabled": true,
                "rcloneCryptPassword": "pw",
                "rcloneCryptOverlayScope": scope,
            });
            if let Some(initial) = initial {
                options["initial_path"] = initial.into();
            }
            options
        };
        // A start folder that ends in a space: no alias can hold it.
        let servers = vec![
            export_server("nas", "sftp", Some(crypt(Some("/mnt/data "), "/vault"))),
            export_server("pub", "ftp", Some(crypt(Some("/pub "), "vault"))),
            export_server("bare", "sftp", Some(crypt(Some("/mnt/data "), ""))),
        ];
        let (outcome, conf) = export_to_string(&servers, "crypt-unaliased-space");
        assert_eq!(
            crypt_remotes(&conf),
            ["nas:/mnt/data /vault", "pub:pub /vault"],
            "{conf}"
        );
        // The whole folder: `remote = bare:/mnt/data ` would open `/mnt/data`.
        let refused: Vec<(&str, &str)> = outcome
            .skipped
            .iter()
            .map(|skip| (skip.name.as_str(), skip.reason.as_str()))
            .collect();
        assert_eq!(
            refused,
            [(
                "bare",
                "it would wrap 'bare:/mnt/data ', whose name ends in a space, which rclone's config cannot hold"
            )]
        );
        let (notes, _) = notes_and_body(&conf, "bare");
        assert!(
            notes
                .join("\n")
                .contains("# crypt overlay for 'bare' not written"),
            "{conf}"
        );

        // No free name for the alias: the folder is written as it is.
        let mut servers = vec![
            export_server("box", "sftp", Some(crypt(Some("/data"), "/vault"))),
            export_server("store", "s3", Some(crypt(None, "/vault"))),
        ];
        servers[1].options.as_mut().unwrap()["bucket"] = "b".into();
        for base in ["box-path", "store-b"] {
            servers.push(export_server(base, "ftp", None));
            for suffix in 2..=MAX_NAME_SUFFIX {
                servers.push(export_server(&format!("{base}-{suffix}"), "ftp", None));
            }
        }
        let (outcome, conf) = export_to_string(&servers, "crypt-unaliased-taken");
        assert_eq!(crypt_remotes(&conf), ["box:/data/vault", "store:b/vault"]);
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
    }

    #[test]
    fn test_import_rclone_internxt_reveals_real_rclone_obscured() {
        // `pass` below was produced by the real rclone binary (`rclone obscure
        // TestPass123`, rclone v1.75.1), so this pins the reveal codec to
        // rclone's actual output for the `internxt` backend's IsPassword field.
        // The second remote has no email, which AeroFTP cannot sign in without,
        // and the import says so instead of calling the type unsupported.
        let conf = "\
[internxt-real]
type = internxt
email = real@example.com
pass = ANMkm3ZpMPvnz_0z5dZ-68G17MaOiI2s3wiL

[internxt-no-email]
type = internxt
pass = ANMkm3ZpMPvnz_0z5dZ-68G17MaOiI2s3wiL
";
        let path = tmp_write(
            conf,
            &format!(
                "aeroftp-test-import-internxt-real-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let internxt: Vec<_> = result
            .servers
            .iter()
            .filter(|s| s.protocol.as_deref() == Some("internxt"))
            .collect();
        assert_eq!(internxt.len(), 1, "only the remote with an email imports");
        assert_eq!(internxt[0].username, "real@example.com");
        assert_eq!(internxt[0].credential.as_deref(), Some("TestPass123"));
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.skipped[0].name, "internxt-no-email");
        assert_eq!(result.skipped[0].reason, "internxt remote has no email");
    }

    /// Every secret the importer reveals into `options` is named in
    /// `IMPORT_SECRET_OPTION_KEYS`, checked on the values rather than the key
    /// names: the crypt password and salt and a Filen API key go in revealed,
    /// and none of them survives `options_without_secrets`.
    #[test]
    fn test_import_secret_option_keys_cover_every_revealed_secret() {
        let secrets = ["CryptPassPlain1", "CryptSaltPlain2", "FilenApiKeyPlain3"];
        let obscured: Vec<String> = secrets
            .iter()
            .map(|s| obscure_password(s).expect("obscure"))
            .collect();
        let conf = format!(
            "\
[base]
type = sftp
host = example.com
user = me

[vault]
type = crypt
remote = base:vault
password = {}
password2 = {}

[filen-acct]
type = filen
email = me@example.com
password = {}
api_key = {}
",
            obscured[0], obscured[1], obscured[0], obscured[2]
        );
        let path = tmp_write(
            &conf,
            &format!(
                "aeroftp-test-import-secret-options-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();

        let raw = serde_json::to_string(
            &result
                .servers
                .iter()
                .map(|s| s.options.clone())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        for secret in secrets {
            assert!(
                raw.contains(secret),
                "the fixture must reach '{secret}':\n{raw}"
            );
        }
        let shown = serde_json::to_string(
            &result
                .servers
                .iter()
                .map(|s| options_without_secrets(s.options.as_ref()))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        for secret in secrets {
            assert!(!shown.contains(secret), "'{secret}' survives:\n{shown}");
        }
    }

    /// A crypt `remote =` may be a connection string, an on-the-fly backend or
    /// a local path, whose parameters can be secrets. None of it is imported
    /// and the reason never repeats a parameter; it used to quote the whole
    /// base, `mys3,secret_access_key=...`, and call it missing from the file.
    #[test]
    fn test_import_rclone_crypt_reason_never_repeats_connection_parameters() {
        let conf = "\
[mys3]
type = s3
provider = AWS
region = eu-west-1
access_key_id = AKIAEXAMPLE

[vault-params]
type = crypt
remote = mys3,secret_access_key=TopSecretValue42:bucket

[vault-onthefly]
type = crypt
remote = :s3,access_key_id=AKIAOTHER,secret_access_key=OtherSecret99:bucket

[vault-local]
type = crypt
remote = /home/me/private-vault
";
        let path = tmp_write(
            conf,
            &format!(
                "aeroftp-test-import-crypt-params-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let reason = |name: &str| {
            result
                .skipped
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.reason.clone())
                .unwrap_or_else(|| panic!("{name} not skipped"))
        };
        assert_eq!(
            reason("vault-params"),
            "crypt remote wraps 'mys3' with connection-string parameters, which AeroFTP cannot carry"
        );
        let all = format!(
            "{:?}",
            result.skipped.iter().map(|s| &s.reason).collect::<Vec<_>>()
        );
        for leaked in [
            "TopSecretValue42",
            "OtherSecret99",
            "AKIAOTHER",
            "secret_access_key",
            "private-vault",
        ] {
            assert!(!all.contains(leaked), "'{leaked}' in a skip reason: {all}");
        }
        assert_eq!(
            reason("vault-onthefly"),
            "crypt remote wraps an on-the-fly backend, which AeroFTP cannot carry"
        );
        assert!(
            reason("vault-local").contains("not a named remote"),
            "{}",
            reason("vault-local")
        );
        assert!(
            !result.servers.iter().any(|s| s.name.starts_with("vault")),
            "no crypt imported over a base it cannot describe"
        );
    }

    /// A remote that cannot import says why. Every missing required field
    /// used to come back as "unsupported rclone type", which sends the reader
    /// looking for a gap in AeroFTP instead of in the file.
    #[test]
    fn test_import_rclone_skip_reasons_name_what_is_missing() {
        let conf = "\
[ftp-no-host]
type = ftp
user = u

[crypt-orphan]
type = crypt
remote = nowhere:vault

[crypt-on-broken]
type = crypt
remote = ftp-no-host:vault

[crypt-empty]
type = crypt

[odd]
type = definitely-not-a-backend
";
        let path = tmp_write(
            conf,
            &format!(
                "aeroftp-test-import-skip-reasons-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let reason = |name: &str| {
            result
                .skipped
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.reason.clone())
                .unwrap_or_else(|| panic!("{name} not skipped: {:?}", result.skipped.len()))
        };
        assert_eq!(reason("ftp-no-host"), "ftp remote has no host");
        assert_eq!(
            reason("crypt-orphan"),
            "crypt remote wraps 'nowhere', which is not in this file"
        );
        assert_eq!(
            reason("crypt-on-broken"),
            "crypt remote wraps 'ftp-no-host': ftp remote has no host"
        );
        assert_eq!(reason("crypt-empty"), "crypt remote has no remote to wrap");
        assert_eq!(
            reason("odd"),
            "unsupported rclone type: definitely-not-a-backend"
        );
        assert!(result.servers.is_empty());
    }

    /// `pass` is an rclone IsPassword field: rclone writes it obscured and
    /// cannot use one that does not reveal. Such a value used to be kept as
    /// the password itself; now the profile imports without one, and says so.
    #[test]
    fn test_import_rclone_internxt_unrevealable_pass_imports_without_it() {
        // Neither is what rclone's Reveal accepts. The first is plain text.
        // The second is the real `rclone obscure TestPass123` output with the
        // URL-safe alphabet swapped for the standard one (`-` to `+`, `_` to
        // `/`): rclone refuses it, while the lenient reveal used elsewhere
        // retries standard base64 and would import it as "TestPass123".
        for bad in ["S3cr3tPass!", "ANMkm3ZpMPvnz/0z5dZ+68G17MaOiI2s3wiL"] {
            let conf =
                format!("[internxt-bad]\ntype = internxt\nemail = me@example.com\npass = {bad}\n");
            let path = tmp_write(
                &conf,
                &format!(
                    "aeroftp-test-import-internxt-bad-{}.conf",
                    std::process::id()
                ),
            );
            let result = import_rclone(&path).unwrap();
            std::fs::remove_file(&path).ok();
            let internxt = result
                .servers
                .iter()
                .find(|s| s.protocol.as_deref() == Some("internxt"))
                .expect("the profile still imports");
            assert_eq!(internxt.credential, None, "'{bad}' is not a password");
            assert_eq!(result.warnings.len(), 1, "'{bad}': no warning");
            assert_eq!(result.warnings[0].name, "internxt-bad");
            let reason = &result.warnings[0].reason;
            assert!(
                reason.starts_with("pass does not reveal")
                    && reason.contains("imported without it"),
                "{reason}"
            );
            // The decoder names the offending symbol and its offset: for a
            // plaintext password that is a piece of it, and this goes to logs.
            assert!(
                !reason.contains("symbol") && !reason.contains("offset"),
                "the reason leaks a piece of the value: {reason}"
            );
        }
    }

    /// After `rclone config reconnect`, rclone's internxt Config stores the
    /// obscured `mnemonic` and an OAuth-shaped `token` in the section. AeroFTP
    /// derives both at every sign-in, so neither may leak into the profile.
    #[test]
    fn test_import_rclone_internxt_ignores_mnemonic_and_token() {
        let conf = "\
[internxt-after-reconnect]
type = internxt
email = real@example.com
pass = ANMkm3ZpMPvnz_0z5dZ-68G17MaOiI2s3wiL
mnemonic = ANMkm3ZpMPvnz_0z5dZ-68G17MaOiI2s3wiL
token = {\"access_token\":\"eyJhbGciOi.x.y\",\"token_type\":\"Bearer\",\"expiry\":\"2026-10-04T00:00:00Z\"}
";
        let path = tmp_write(
            conf,
            &format!(
                "aeroftp-test-import-internxt-reconnected-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let internxt = result
            .servers
            .iter()
            .find(|s| s.protocol.as_deref() == Some("internxt"))
            .expect("internxt server present");
        assert_eq!(internxt.credential.as_deref(), Some("TestPass123"));
        assert_eq!(internxt.options, None, "no mnemonic or token in options");
        assert!(result.provider_secrets.is_empty(), "no token imported");
        assert!(result.warnings.is_empty());
    }

    fn api_key_server(
        name: &str,
        protocol: &str,
        host: &str,
        username: &str,
        options: Option<serde_json::Value>,
    ) -> RcloneExportServer {
        RcloneExportServer {
            id: name.to_string(),
            name: name.to_string(),
            host: host.to_string(),
            port: 443,
            username: username.to_string(),
            protocol: Some(protocol.to_string()),
            options,
            provider_id: Some(protocol.to_string()),
        }
    }

    /// Drime, Cloudinary and ImageKit used to be refused as "not
    /// exportable". Their rclone fields are not `IsPassword` (rclone v1.75.1),
    /// so the keys are written exactly as AeroFTP holds them: rclone sends
    /// these fields as they are, and an obscured one is a wrong key.
    #[test]
    fn test_export_rclone_api_key_providers_write_their_keys_plain() {
        let servers = vec![
            api_key_server("dr", "drime", "app.drime.cloud", "api-token", None),
            api_key_server(
                "cl",
                "cloudinary",
                "api.cloudinary.com",
                "599944212611461",
                Some(serde_json::json!({ "bucket": "demo-cloud" })),
            ),
            api_key_server(
                "ik",
                "imagekit",
                "api.imagekit.io",
                "demo_id",
                Some(serde_json::json!({ "imagekit_public_key": "public_abc=" })),
            ),
            // The dashboard URL pasted whole, trailing slash included.
            api_key_server(
                "ik-url",
                "imagekit",
                "api.imagekit.io",
                "https://ik.imagekit.io/other_id/",
                Some(serde_json::json!({ "imagekit_public_key": "public_def=" })),
            ),
        ];
        let passwords: HashMap<String, String> = [
            ("dr", "12|drimeTokenValue"),
            ("cl", "hwPq3vxxVum2xqOoHU7bJ6Cqnp8"),
            ("ik", "private_abc="),
            ("ik-url", "private_def="),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-export-api-key-providers-{}.conf",
            std::process::id()
        ));
        let outcome = export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert_eq!(outcome.exported, 4, "{conf}");
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        for section in [
            "[dr]\ntype = drime\naccess_token = 12|drimeTokenValue\n",
            "[cl]\ntype = cloudinary\ncloud_name = demo-cloud\napi_key = 599944212611461\n\
             api_secret = hwPq3vxxVum2xqOoHU7bJ6Cqnp8\n",
            "[ik]\ntype = imagekit\nendpoint = https://ik.imagekit.io/demo_id\n\
             public_key = public_abc=\nprivate_key = private_abc=\n",
            "[ik-url]\ntype = imagekit\nendpoint = https://ik.imagekit.io/other_id\n\
             public_key = public_def=\nprivate_key = private_def=\n",
        ] {
            assert!(conf.contains(section), "missing:\n{section}\nin:\n{conf}");
        }
    }

    /// rclone's `dosya` backend keeps `api_key` in clear (`Sensitive`, not
    /// `IsPassword`): an import that revealed it or an export that obscured
    /// it would hand over a key every call refuses. The workspace travels as
    /// `workspace_id`, a custom `api_url` is refused, and a remote without a
    /// workspace stays without one (the provider then adopts the only one).
    #[test]
    fn a_native_dosya_remote_round_trips_its_key_in_clear_and_its_workspace() {
        // A key that also decodes as an obscured value, so a reveal would
        // change it.
        let key = "jux3pFx5rDYgmXi0rjy5CWhBCyCRMiJMswW7zVQl";
        assert!(matches!(reveal_obscured(key), Ok(ref r) if !r.is_empty()));
        let conf = format!(
            "[ds]\ntype = dosya\napi_key = {key}\nworkspace_id = ws_team\n\n\
             [ds-only]\ntype = dosya\napi_key = dos_plain\n\n\
             [ds-elsewhere]\ntype = dosya\napi_key = dos_x\napi_url = https://staging.example.test/api\n"
        );
        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-import-dosya-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let server = |name: &str| result.servers.iter().find(|s| s.name == name);

        let ds = server("ds").expect("ds imported");
        assert_eq!(ds.protocol.as_deref(), Some("dosya"));
        assert_eq!(ds.host, "api.dosya.dev");
        assert_eq!(ds.port, 443);
        assert_eq!(ds.username, "api-key");
        assert_eq!(ds.credential.as_deref(), Some(key));
        assert_eq!(ds.options, Some(serde_json::json!({ "bucket": "ws_team" })));
        let only = server("ds-only").expect("ds-only imported");
        assert_eq!(only.credential.as_deref(), Some("dos_plain"));
        assert_eq!(only.options, None);
        assert!(
            server("ds-elsewhere").is_none(),
            "a custom api_url must not import as a profile for api.dosya.dev"
        );

        let servers = vec![api_key_server(
            "ds",
            "dosya",
            "api.dosya.dev",
            "api-key",
            ds.options.clone(),
        )];
        let passwords: HashMap<String, String> = [("ds".to_string(), key.to_string())].into();
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-export-dosya-{}.conf",
            std::process::id()
        ));
        let outcome = export_rclone(&servers, &passwords, &tmp).expect("should export");
        let written = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();
        assert_eq!(outcome.exported, 1, "{written}");
        let section = format!("[ds]\ntype = dosya\napi_key = {key}\nworkspace_id = ws_team\n");
        assert!(
            written.contains(&section),
            "missing:\n{section}\nin:\n{written}"
        );
    }

    /// A Dosya start folder is exported as `<name>-path` relative to the
    /// workspace root and folded back into `/docs` on import; a profile with
    /// no start folder exports and imports without one.
    #[test]
    fn a_native_dosya_start_folder_round_trips_through_rclone_alias() {
        for (initial, tag) in [(Some("/docs"), "ds-rt-docs"), (None, "ds-rt-root")] {
            let mut options = Some(serde_json::json!({ "bucket": "ws_team" }));
            crate::bridge_commands::inject_rclone_path_export_options(
                &mut options,
                "dosya",
                initial,
            );
            let servers = vec![api_key_server(
                "ds",
                "dosya",
                "api.dosya.dev",
                "api-key",
                options,
            )];
            let (outcome, conf) = export_with_passwords(&servers, &[("ds", "dos_plain")], tag);
            if initial.is_some() {
                assert_eq!(outcome.exported, 2, "{conf}");
                assert!(conf.contains("remote = ds:docs\n"), "{conf}");
            } else {
                assert_eq!(outcome.exported, 1, "{conf}");
                assert!(!conf.contains("type = alias"), "{conf}");
            }
            assert!(outcome.warnings.is_empty(), "{tag}: {:?}", outcome.warnings);
            let result = import_text(&conf, tag);
            assert_eq!(
                result.servers.len(),
                1,
                "{tag}: alias folds into its base profile: {conf}"
            );
            let ds = imported(&result, "ds");
            assert_eq!(ds.protocol.as_deref(), Some("dosya"));
            assert_eq!(ds.initial_path.as_deref(), initial, "{tag}");
            assert_eq!(ds.credential.as_deref(), Some("dos_plain"));
            assert_eq!(
                ds.options
                    .as_ref()
                    .and_then(|o| o.get("bucket"))
                    .and_then(|b| b.as_str()),
                Some("ws_team"),
                "{tag}"
            );
        }
    }

    /// `team<archive>` or a single quote in a Dosya alias path is written by
    /// rclone's default encoding as `＜`/`＇` on the server, so the alias is
    /// refused instead of opening another folder; ordinary names import, and
    /// a custom `encoding` on the base remote refuses the path too.
    #[test]
    fn dosya_alias_into_a_folder_rclone_renames_is_refused() {
        let base = "[ds]\ntype = dosya\napi_key = dos_plain\nworkspace_id = ws_team\n";
        let conf = format!(
            "{base}\n[angle]\ntype = alias\nremote = ds:team<archive>\n\n\
             [quote]\ntype = alias\nremote = ds:team'archive\n\n\
             [plain]\ntype = alias\nremote = ds:team/docs\n\n\
             [ds-enc]\ntype = dosya\napi_key = dos_plain\nencoding = Slash\n\n\
             [custom-enc]\ntype = alias\nremote = ds-enc:team/docs\n"
        );
        let result = import_text(&conf, "dosya-alias-encoding");
        for refused in ["angle", "quote", "custom-enc"] {
            assert!(
                skip_reason(&result, refused).contains("encoding"),
                "{refused}: {:?}",
                result.skipped
            );
        }
        let plain = imported(&result, "plain");
        assert_eq!(plain.initial_path.as_deref(), Some("/team/docs"));
        assert_eq!(plain.protocol.as_deref(), Some("dosya"));
        assert_eq!(
            plain
                .options
                .as_ref()
                .and_then(|o| o.get("bucket"))
                .and_then(|b| b.as_str()),
            Some("ws_team")
        );
    }

    /// Exporting a Dosya start folder rclone's default encoding renames leaves
    /// the start folder out with a warning instead of writing an alias that
    /// opens a different folder; a normal start folder exports cleanly.
    #[test]
    fn dosya_start_folder_rclone_would_rename_is_reported_not_aliased() {
        let mut options = Some(serde_json::json!({ "bucket": "ws_team" }));
        crate::bridge_commands::inject_rclone_path_export_options(
            &mut options,
            "dosya",
            Some("/team<archive>"),
        );
        let servers = vec![api_key_server(
            "ds",
            "dosya",
            "api.dosya.dev",
            "api-key",
            options,
        )];
        let (outcome, conf) =
            export_with_passwords(&servers, &[("ds", "dos_plain")], "ds-angle-export");
        assert_eq!(outcome.exported, 1, "{conf}");
        assert!(!conf.contains("type = alias"), "{conf}");
        assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
        assert!(
            outcome.warnings[0].reason.contains("dosya encoding"),
            "{:?}",
            outcome.warnings
        );
    }

    /// Written by the real rclone binary (`rclone config create`, v1.75.1),
    /// which stores all three backends' keys plain. The keys decode as
    /// obscured values, so a reveal anywhere on this path would change them.
    #[test]
    fn test_import_rclone_api_key_providers_from_real_rclone_config() {
        let conf = "\
[dr]
type = drime
access_token = jux3pFx5rDYgmXi0rjy5CWhBCyCRMiJMswW7zVQl

[cl]
type = cloudinary
cloud_name = demo-cloud
api_key = 599944212611461
api_secret = hwPq3vxxVum2xqOoHU7bJ6Cqnp8

[ik]
type = imagekit
endpoint = https://ik.imagekit.io/demo_id
public_key = public_Xy12AbCdEfGhIjKlMnOpQrStU=
private_key = private_PaLkUDUPvkI4w8tUjcdPfljtLGJv

[lu]
type = filelu
key = RC_abcdefghijklmnopqrst
";
        for key in [
            "jux3pFx5rDYgmXi0rjy5CWhBCyCRMiJMswW7zVQl",
            "hwPq3vxxVum2xqOoHU7bJ6Cqnp8",
            "private_PaLkUDUPvkI4w8tUjcdPfljtLGJv",
        ] {
            assert!(
                matches!(reveal_obscured(key), Ok(ref r) if !r.is_empty()),
                "{key} no longer decodes, so it no longer tests anything"
            );
        }
        let path = tmp_write(
            conf,
            &format!(
                "aeroftp-test-import-api-key-real-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let server = |name: &str| {
            result
                .servers
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} not imported"))
        };

        let dr = server("dr");
        assert_eq!(dr.protocol.as_deref(), Some("drime"));
        assert_eq!(dr.host, "app.drime.cloud");
        assert_eq!(dr.username, "api-token");
        assert_eq!(
            dr.credential.as_deref(),
            Some("jux3pFx5rDYgmXi0rjy5CWhBCyCRMiJMswW7zVQl")
        );

        let cl = server("cl");
        assert_eq!(cl.protocol.as_deref(), Some("cloudinary"));
        assert_eq!(cl.host, "api.cloudinary.com");
        assert_eq!(cl.username, "599944212611461");
        assert_eq!(
            cl.credential.as_deref(),
            Some("hwPq3vxxVum2xqOoHU7bJ6Cqnp8")
        );
        assert_eq!(
            cl.options,
            Some(serde_json::json!({ "bucket": "demo-cloud" }))
        );

        let ik = server("ik");
        assert_eq!(ik.protocol.as_deref(), Some("imagekit"));
        assert_eq!(ik.host, "api.imagekit.io");
        assert_eq!(ik.username, "https://ik.imagekit.io/demo_id");
        assert_eq!(
            ik.credential.as_deref(),
            Some("private_PaLkUDUPvkI4w8tUjcdPfljtLGJv")
        );
        assert_eq!(
            ik.options,
            Some(serde_json::json!({ "imagekit_public_key": "public_Xy12AbCdEfGhIjKlMnOpQrStU=" }))
        );

        let lu = result
            .skipped
            .iter()
            .find(|s| s.name == "lu")
            .expect("the FileLu remote is skipped");
        assert!(lu.reason.contains("Rclone key"), "{}", lu.reason);
        assert!(result.warnings.is_empty());
    }

    /// What AeroFTP exports for Drime, Cloudinary and ImageKit imports back as
    /// the same profile, public key included.
    #[test]
    fn test_export_rclone_api_key_providers_roundtrip() {
        let servers = vec![
            api_key_server("dr", "drime", "app.drime.cloud", "api-token", None),
            api_key_server(
                "cl",
                "cloudinary",
                "api.cloudinary.com",
                "599944212611461",
                Some(serde_json::json!({ "bucket": "demo-cloud" })),
            ),
            api_key_server(
                "ik",
                "imagekit",
                "api.imagekit.io",
                "https://ik.imagekit.io/demo_id",
                Some(serde_json::json!({ "imagekit_public_key": "public_abc=" })),
            ),
        ];
        let passwords: HashMap<String, String> = [
            ("dr", "12|drimeTokenValue"),
            ("cl", "hwPq3vxxVum2xqOoHU7bJ6Cqnp8"),
            ("ik", "private_abc="),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-roundtrip-api-key-{}.conf",
            std::process::id()
        ));
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let result = import_rclone(&tmp).unwrap();
        std::fs::remove_file(&tmp).ok();

        assert_eq!(
            result.servers.len(),
            3,
            "skipped: {:?}",
            result.skipped.len()
        );
        for original in &servers {
            let back = result
                .servers
                .iter()
                .find(|s| s.name == original.name)
                .unwrap_or_else(|| panic!("{} did not come back", original.name));
            assert_eq!(back.protocol, original.protocol, "{}", original.name);
            assert_eq!(back.host, original.host, "{}", original.name);
            assert_eq!(back.username, original.username, "{}", original.name);
            assert_eq!(back.options, original.options, "{}", original.name);
            assert_eq!(
                back.credential.as_deref(),
                passwords.get(&original.name).map(String::as_str),
                "{}",
                original.name
            );
        }
    }

    /// Remotes AeroFTP would open onto other content, or cannot sign in to,
    /// are skipped with the reason instead of imported.
    #[test]
    fn test_import_rclone_api_key_providers_refuse_what_aeroftp_cannot_open() {
        let conf = "\
[dr-ws]
type = drime
access_token = token
workspace_id = 42

[dr-root]
type = drime
access_token = token
root_folder_id = 1234

[dr-empty]
type = drime

[cl-eu]
type = cloudinary
cloud_name = demo-cloud
api_key = 1
api_secret = s
upload_prefix = https://api-eu.cloudinary.com

[cl-nameless]
type = cloudinary
api_key = 1
api_secret = s

[ik-no-endpoint]
type = imagekit
public_key = p
private_key = k
";
        let path = tmp_write(
            conf,
            &format!(
                "aeroftp-test-import-api-key-refused-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert!(result.servers.is_empty(), "{:?}", result.servers.len());
        for (name, needle) in [
            ("dr-ws", "workspace_id"),
            ("dr-root", "root_folder_id"),
            ("dr-empty", "no access_token"),
            ("cl-eu", "upload_prefix"),
            ("cl-nameless", "no cloud_name"),
            ("ik-no-endpoint", "no endpoint"),
        ] {
            let skipped = result
                .skipped
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} not reported"));
            assert!(
                skipped.reason.contains(needle),
                "{name}: {}",
                skipped.reason
            );
        }
    }

    /// A Cloudinary profile without its cloud name and an ImageKit profile
    /// without the public key would be remotes rclone cannot use (ImageKit's
    /// it refuses to create), so neither is written and each says why.
    #[test]
    fn test_export_rclone_skips_api_key_providers_missing_a_required_field() {
        let servers = vec![
            api_key_server(
                "cl",
                "cloudinary",
                "api.cloudinary.com",
                "599944212611461",
                None,
            ),
            api_key_server("ik", "imagekit", "api.imagekit.io", "demo_id", None),
            api_key_server("dr", "drime", "app.drime.cloud", "api-token", None),
        ];
        let (outcome, conf) = export_to_string(&servers, "api-key-missing-field");

        assert_eq!(outcome.exported, 1, "only Drime:\n{conf}");
        assert!(!conf.contains("[cl]"), "{conf}");
        assert!(!conf.contains("[ik]"), "{conf}");
        let reason = |name: &str| {
            outcome
                .skipped
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.reason.clone())
                .unwrap_or_else(|| panic!("{name} not reported: {:?}", outcome.skipped))
        };
        assert!(reason("cl").contains("cloud name"), "{}", reason("cl"));
        assert!(reason("ik").contains("public key"), "{}", reason("ik"));
    }

    fn kdrive_server(name: &str, options: Option<serde_json::Value>) -> RcloneExportServer {
        api_key_server(name, "kdrive", "api.infomaniak.com", "api-token", options)
    }

    const KD_TOKEN: &str = r#"{"access_token":"kdrive-synthetic-token"}"#;

    /// A `[kd]` rclone kDrive section; `body` carries drive_id,
    /// root_folder_id and token.
    fn kdrive_conf(body: &str) -> String {
        format!("[kd]\ntype = kdrive\n{body}")
    }

    /// The reason `kd` was skipped for, with no profile imported.
    fn kdrive_skip_reason(conf: &str, tag: &str) -> String {
        let result = import_text(conf, tag);
        assert!(result.servers.is_empty(), "{tag}");
        skip_reason(&result, "kd").to_string()
    }

    /// Export writes the static Bearer token blob and the whole-root
    /// `root_folder_id`; the import reads back one profile whose options
    /// carry the drive ID under both keys the GUI (`bucket`) and the CLI
    /// (`drive_id`) connect paths read.
    #[test]
    fn kdrive_round_trip() {
        let servers = vec![kdrive_server(
            "kd",
            Some(serde_json::json!({ "drive_id": "12345" })),
        )];
        let (outcome, conf) =
            export_with_passwords(&servers, &[("kd", "kdrive-synthetic-token")], "kdrive-rt");
        assert_eq!(outcome.exported, 1, "{conf}");
        assert!(
            conf.contains(
                "[kd]\ntype = kdrive\ndrive_id = 12345\nroot_folder_id = 1\n\
                 token = {\"access_token\":\"kdrive-synthetic-token\",\"token_type\":\"Bearer\"}\n"
            ),
            "{conf}"
        );

        let result = import_text(&conf, "kdrive-rt");
        let kd = imported(&result, "kd");
        assert_eq!(kd.protocol.as_deref(), Some("kdrive"));
        assert_eq!(kd.credential.as_deref(), Some("kdrive-synthetic-token"));
        assert_eq!(
            kd.options,
            Some(serde_json::json!({ "drive_id": "12345", "bucket": "12345" }))
        );
        assert_eq!(kd.initial_path, None);
    }

    /// Only the static Bearer shape parses: `token_type` absent, null,
    /// empty or Bearer in any case, and `expiry` absent, null or Go's zero
    /// time. OAuth blobs, unknown or duplicated fields, mixed-case keys,
    /// malformed JSON and non-graphic tokens are refused with one fixed
    /// reason that quotes nothing.
    #[test]
    fn kdrive_import_token_forms() {
        for token in [
            KD_TOKEN,
            r#"{"access_token":"kdrive-synthetic-token","token_type":"bearer"}"#,
            r#"{"access_token":"kdrive-synthetic-token","token_type":null,"expiry":null}"#,
            r#"{"access_token":"kdrive-synthetic-token","token_type":""}"#,
            r#"{"access_token":"kdrive-synthetic-token","expiry":"0001-01-01T00:00:00Z"}"#,
        ] {
            assert_eq!(
                kdrive_static_token_from_rclone(token).ok().as_deref(),
                Some("kdrive-synthetic-token"),
                "{token}"
            );
        }
        for token in [
            r#"{"access_token":"s3cr3t","refresh_token":"r"}"#,
            r#"{"access_token":"s3cr3t","refresh_token":null}"#,
            r#"{"access_token":"s3cr3t","refresh_token":""}"#,
            r#"{"access_token":"s3cr3t","expiry":"2030-01-01T00:00:00Z"}"#,
            r#"{"access_token":"s3cr3t","expiry":null,"expiry":"2030-01-01T00:00:00Z"}"#,
            "not-json-s3cr3t",
            r#"{"token_type":"Bearer"}"#,
            r#"{"access_token":"s3cr3t","token_type":"MAC"}"#,
            r#"{"Access_Token":"s3cr3t"}"#,
            r#"{"access_token":"s3cr3t","id_token":"i"}"#,
            r#"{"access_token":"s3cr3t secret"}"#,
            "",
        ] {
            let reason = kdrive_static_token_from_rclone(token).unwrap_err();
            assert!(reason.contains("Infomaniak Manager"), "{token}: {reason}");
            assert!(!reason.contains("s3cr3t"), "{token}: {reason}");
        }
        // The refusal reaches the import report for a real section, and a
        // missing token line is refused the same way.
        for (tag, body) in [
            (
                "oauth",
                format!(
                    "drive_id = 12345\nroot_folder_id = 1\ntoken = {token}\n",
                    token = r#"{"access_token":"s3cr3t","refresh_token":"r"}"#
                ),
            ),
            ("none", "drive_id = 12345\nroot_folder_id = 1\n".to_string()),
        ] {
            let reason = kdrive_skip_reason(&kdrive_conf(&body), &format!("kd-token-{tag}"));
            assert!(reason.contains("Infomaniak Manager"), "{tag}: {reason}");
            assert!(!reason.contains("s3cr3t"), "{tag}: {reason}");
        }
    }

    /// Only the whole-drive root, the default endpoint and a numeric drive
    /// ID import: rclone's Private/other roots open different content, and
    /// a non-default endpoint or non-decimal drive ID is refused before it
    /// can reach a URL.
    #[test]
    fn kdrive_import_rejects_scope_endpoint_and_drive_id() {
        for (tag, drive, root, extra, needle) in [
            (
                "endpoint",
                "12345",
                "1",
                "endpoint = https://example.test\n",
                "endpoint",
            ),
            (
                "endpoint-http",
                "12345",
                "1",
                "endpoint = http://api.infomaniak.com\n",
                "endpoint",
            ),
            ("root-private", "12345", "Private", "", "root_folder_id = 1"),
            ("root-two", "12345", "2", "", "root_folder_id = 1"),
            ("drive-alpha", "12a3-secret-marker", "1", "", "drive_id"),
            ("drive-traversal", "../1", "1", "", "drive_id"),
        ] {
            let conf = kdrive_conf(&format!(
                "drive_id = {drive}\nroot_folder_id = {root}\n{extra}token = {KD_TOKEN}\n"
            ));
            let reason = kdrive_skip_reason(&conf, &format!("kd-scope-{tag}"));
            assert!(reason.contains(needle), "{tag}: {reason}");
            assert!(!reason.contains("secret-marker"), "{tag}: {reason}");
        }
        // A missing key is the same refusal as the wrong value.
        for (tag, body, needle) in [
            (
                "root-missing",
                format!("drive_id = 12345\ntoken = {KD_TOKEN}\n"),
                "root_folder_id = 1",
            ),
            (
                "drive-missing",
                format!("root_folder_id = 1\ntoken = {KD_TOKEN}\n"),
                "drive_id",
            ),
        ] {
            let reason = kdrive_skip_reason(&kdrive_conf(&body), &format!("kd-scope-{tag}"));
            assert!(reason.contains(needle), "{tag}: {reason}");
        }
    }

    /// Export reads the drive ID through the option normalization the
    /// connect paths use: `drive_id` (string, number or camelCase) and the
    /// GUI's legacy `bucket`, the latter only when `drive_id` is absent and
    /// refused when the two disagree. Missing credentials, a missing or
    /// non-numeric drive and a token that is not ASCII graphic skip the
    /// profile before it claims a section name.
    #[test]
    fn kdrive_export_drive_id_forms_and_skips() {
        let servers = |options: serde_json::Value| vec![kdrive_server("kd", Some(options))];
        let skip_reason = |options: serde_json::Value, passwords: &[(&str, &str)], tag: &str| {
            let (outcome, conf) = export_with_passwords(&servers(options), passwords, tag);
            assert_eq!(outcome.exported, 0, "{tag}: {conf}");
            assert_eq!(outcome.skipped.len(), 1, "{tag}: {:?}", outcome.skipped);
            outcome.skipped[0].reason.clone()
        };
        let tok = vec![("kd", "kdrive-synthetic-token")];
        for (tag, options, line) in [
            (
                "string",
                serde_json::json!({ "drive_id": "12345" }),
                "drive_id = 12345\n",
            ),
            (
                "numeric",
                serde_json::json!({ "drive_id": 12345 }),
                "drive_id = 12345\n",
            ),
            (
                "camelcase",
                serde_json::json!({ "driveId": "678" }),
                "drive_id = 678\n",
            ),
            (
                "bucket-legacy",
                serde_json::json!({ "bucket": "12345" }),
                "drive_id = 12345\n",
            ),
            (
                "both-same",
                serde_json::json!({ "drive_id": "12345", "bucket": "12345" }),
                "drive_id = 12345\n",
            ),
        ] {
            let (outcome, conf) =
                export_with_passwords(&servers(options), &tok, &format!("kd-export-{tag}"));
            assert_eq!(outcome.exported, 1, "{tag}: {conf}");
            assert!(conf.contains(line), "{tag}: {conf}");
        }

        for (tag, options, passwords, needle) in [
            (
                "conflict",
                serde_json::json!({ "drive_id": "1", "bucket": "2" }),
                tok.clone(),
                "different drives",
            ),
            (
                "no-token",
                serde_json::json!({ "drive_id": "12345" }),
                Vec::new(),
                "Infomaniak Manager",
            ),
            (
                "bad-drive",
                serde_json::json!({ "drive_id": "12a3-secret-marker" }),
                tok.clone(),
                "drive_id",
            ),
            (
                "spaced-token",
                serde_json::json!({ "drive_id": "12345" }),
                vec![("kd", "has space secret")],
                "Infomaniak Manager",
            ),
        ] {
            let reason = skip_reason(options, &passwords, &format!("kd-skip-{tag}"));
            assert!(reason.contains(needle), "{tag}: {reason}");
            assert!(
                !reason.contains("secret-marker") && !reason.contains("has space secret"),
                "{tag}: {reason}"
            );
        }

        // A token carrying a line break next to a good profile: the good
        // remote is written, the dirty one is not, and nothing it carried
        // becomes a section of its own.
        let dirty = vec![
            kdrive_server("kd", Some(serde_json::json!({ "drive_id": "12345" }))),
            export_server("plain", "ftp", None),
        ];
        let (outcome, conf) = export_with_passwords(
            &dirty,
            &[("kd", "abc-secret-marker\n[evil]\ntype = local")],
            "kd-dirty-token",
        );
        assert_eq!(outcome.exported, 1, "{conf}");
        assert!(conf.contains("[plain]\ntype = ftp"), "{conf}");
        assert!(!conf.contains("[evil]") && !conf.contains("abc-secret-marker"));
        assert!(
            outcome
                .skipped
                .iter()
                .any(|s| s.name == "kd" && s.reason.contains("Infomaniak Manager")),
            "{:?}",
            outcome.skipped
        );
    }

    /// A start folder rclone's kdrive encoding would rename (` Docs` is
    /// `␠Docs` on the wire) is not exported as an alias: the remote stays at
    /// the drive root and the report says the folder was left out. An
    /// ordinary folder still travels.
    #[test]
    fn kdrive_start_folder_rclone_would_rename_is_reported_not_aliased() {
        // The trailing space meets the older "ends in a space" branch first;
        // the others only the kDrive one.
        for (path, tag, reason) in [
            ("/Common documents/ Docs", "kd-lead", "kdrive encoding"),
            ("/Private/Report ", "kd-trail", "ends in a space"),
            ("/Private/./x", "kd-dot", "kdrive encoding"),
            ("/Cafe\u{301}", "kd-nfd", "kdrive encoding"),
            ("/Common\\Docs", "kd-backslash", "kdrive encoding"),
        ] {
            let servers = vec![kdrive_server(
                "kd",
                Some(serde_json::json!({ "drive_id": "12345", "initial_path": path })),
            )];
            let (outcome, conf) =
                export_with_passwords(&servers, &[("kd", "kdrive-synthetic-token")], tag);
            assert_eq!(outcome.exported, 1, "{tag}: {conf}");
            assert!(!conf.contains("type = alias"), "{tag}: {conf}");
            assert!(conf.contains("omitted"), "{tag}: {conf}");
            assert_eq!(outcome.warnings.len(), 1, "{tag}: {:?}", outcome.warnings);
            assert_eq!(outcome.warnings[0].name, "kd", "{tag}");
            assert!(
                outcome.warnings[0].reason.contains(reason),
                "{tag}: {:?}",
                outcome.warnings
            );
        }

        let servers = vec![kdrive_server(
            "kd",
            Some(serde_json::json!({ "drive_id": "12345", "initial_path": "/Docs/2026" })),
        )];
        let (outcome, conf) =
            export_with_passwords(&servers, &[("kd", "kdrive-synthetic-token")], "kd-plain");
        assert!(conf.contains("remote = kd:Docs/2026\n"), "{conf}");
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    }

    /// An alias into a kDrive folder whose name rclone's encoding rewrites
    /// (`kd:Common/ Docs` opens `␠Docs`, not ` Docs`), or over a remote that
    /// sets its own `encoding`, is refused instead of opening a folder rclone
    /// does not open; its sibling with an ordinary name imports.
    #[test]
    fn kdrive_alias_into_a_folder_rclone_renames_is_refused() {
        let base = kdrive_conf(&format!(
            "drive_id = 12345\nroot_folder_id = 1\ntoken = {KD_TOKEN}\n"
        ));
        let conf = format!(
            "{base}\n[spaced]\ntype = alias\nremote = kd:Common/ Docs\n\n\
             [nfd]\ntype = alias\nremote = kd:Cafe\u{301}\n\n\
             [backslash]\ntype = alias\nremote = kd:Common\\Docs\n\n\
             [plain]\ntype = alias\nremote = kd:Common/Docs\n"
        );
        let result = import_text(&conf, "kd-alias-space");
        for refused in ["spaced", "nfd", "backslash"] {
            assert!(
                skip_reason(&result, refused).contains("encoding"),
                "{refused}: {:?}",
                result.skipped
            );
        }
        assert_eq!(
            imported(&result, "plain").initial_path.as_deref(),
            Some("/Common/Docs")
        );

        let encoded = kdrive_conf(&format!(
            "drive_id = 12345\nroot_folder_id = 1\nencoding = Slash\ntoken = {KD_TOKEN}\n"
        ));
        let conf = format!("{encoded}\n[plain]\ntype = alias\nremote = kd:Common/Docs\n");
        let result = import_text(&conf, "kd-alias-encoding");
        assert!(
            skip_reason(&result, "plain").contains("encoding"),
            "{:?}",
            result.skipped
        );
    }

    /// A start folder or crypt folder with a line break is checked as
    /// stored, before the INI sanitizer strips it: stripped, `/srv/a\nb`
    /// became `/srv/ab`, another folder, and its alias or crypt was written
    /// without a warning. Every protocol with a start-folder alias, kDrive
    /// included.
    #[test]
    fn paths_with_a_line_break_are_checked_before_the_sanitizer() {
        let sftp = |options: serde_json::Value| RcloneExportServer {
            id: "nas".to_string(),
            name: "nas".to_string(),
            host: "nas.example.test".to_string(),
            port: 22,
            username: "nasuser".to_string(),
            protocol: Some("sftp".to_string()),
            options: Some(options),
            provider_id: None,
        };
        let crypt = |extra: serde_json::Value| {
            let mut options = serde_json::json!({
                "rcloneCryptEnabled": true,
                "rcloneCryptPassword": "synthetic-crypt-secret",
            });
            options
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            options
        };
        let line_break_warned = |outcome: &RcloneExportOutcome, name: &str, tag: &str| {
            assert_eq!(outcome.warnings.len(), 1, "{tag}: {:?}", outcome.warnings);
            assert_eq!(outcome.warnings[0].name, name, "{tag}");
            assert!(
                outcome.warnings[0].reason.contains("line break"),
                "{tag}: {:?}",
                outcome.warnings
            );
        };
        let crypt_refused = |outcome: &RcloneExportOutcome, conf: &str, name: &str, tag: &str| {
            assert!(!conf.contains("type = crypt"), "{tag}: {conf}");
            assert!(
                outcome
                    .skipped
                    .iter()
                    .any(|s| s.name == name && s.reason.contains("line break")),
                "{tag}: {:?}",
                outcome.skipped
            );
        };

        // The start folder: no alias, for kDrive and for sftp.
        for (path, tag) in [("/Common/A\nB", "kd-lf"), ("/Common/A\r\nB", "kd-crlf")] {
            let servers = vec![kdrive_server(
                "kd",
                Some(serde_json::json!({ "drive_id": "12345", "initial_path": path })),
            )];
            let (outcome, conf) =
                export_with_passwords(&servers, &[("kd", "kdrive-synthetic-token")], tag);
            assert!(!conf.contains("type = alias"), "{tag}: {conf}");
            assert!(!conf.contains("Common/AB"), "{tag}: {conf}");
            line_break_warned(&outcome, "kd", tag);
        }
        let servers = vec![sftp(serde_json::json!({ "initial_path": "/srv/a\nb" }))];
        let (outcome, conf) = export_with_passwords(&servers, &[("nas", "secret")], "sftp-lf");
        assert!(conf.contains("[nas]"), "{conf}");
        assert!(!conf.contains("type = alias"), "{conf}");
        assert!(!conf.contains("/srv/ab"), "{conf}");
        line_break_warned(&outcome, "nas", "sftp-lf");

        // A crypt over a start folder with a line break, with no scope of its
        // own: it would wrap the stripped folder.
        let servers = vec![kdrive_server(
            "kd",
            Some(crypt(
                serde_json::json!({ "drive_id": "12345", "initial_path": "/Common/A\nB" }),
            )),
        )];
        let (outcome, conf) = export_with_passwords(
            &servers,
            &[("kd", "kdrive-synthetic-token")],
            "kd-crypt-start-lf",
        );
        crypt_refused(&outcome, &conf, "kd", "kd-crypt-start-lf");

        // A crypt whose own scope holds a line break.
        let servers = vec![kdrive_server(
            "kd",
            Some(crypt(
                serde_json::json!({ "drive_id": "12345", "rcloneCryptOverlayScope": "/va\nult" }),
            )),
        )];
        let (outcome, conf) = export_with_passwords(
            &servers,
            &[("kd", "kdrive-synthetic-token")],
            "kd-crypt-scope-lf",
        );
        crypt_refused(&outcome, &conf, "kd", "kd-crypt-scope-lf");
        let servers = vec![sftp(crypt(
            serde_json::json!({ "rcloneCryptOverlayScope": "/va\nult" }),
        ))];
        let (outcome, conf) =
            export_with_passwords(&servers, &[("nas", "secret")], "sftp-crypt-lf");
        crypt_refused(&outcome, &conf, "nas", "sftp-crypt-lf");
        // An imported crypt target is a path too.
        let servers = vec![sftp(crypt(
            serde_json::json!({ "rcloneCryptRemote": "nas:/en\nc" }),
        ))];
        let (outcome, conf) =
            export_with_passwords(&servers, &[("nas", "secret")], "sftp-crypt-remote-lf");
        crypt_refused(&outcome, &conf, "nas", "sftp-crypt-remote-lf");
        // A line break at either edge of the target is refused as well,
        // though the selector would trim it away.
        for (tag, remote) in [
            ("sftp-crypt-remote-trailing-lf", "nas:/vault\n"),
            ("sftp-crypt-remote-leading-crlf", "\r\nnas:/vault"),
        ] {
            let servers = vec![sftp(crypt(
                serde_json::json!({ "rcloneCryptRemote": remote }),
            ))];
            let (outcome, conf) = export_with_passwords(&servers, &[("nas", "secret")], tag);
            crypt_refused(&outcome, &conf, "nas", tag);
        }
        // An imported crypt target leaves the overlay scope unused: a line
        // break there refuses nothing, and the crypt wraps the target.
        let servers = vec![sftp(crypt(serde_json::json!({
            "rcloneCryptRemote": "nas:/vault",
            "rcloneCryptOverlayScope": "/old\nfolder",
        })))];
        let (outcome, conf) =
            export_with_passwords(&servers, &[("nas", "secret")], "sftp-unused-scope-lf");
        assert!(conf.contains("type = crypt"), "{conf}");
        assert!(conf.contains("remote = nas:/vault\n"), "{conf}");
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);

        // The same folders without the line break travel.
        let servers = vec![kdrive_server(
            "kd",
            Some(serde_json::json!({ "drive_id": "12345", "initial_path": "/Common/AB" })),
        )];
        let (outcome, conf) =
            export_with_passwords(&servers, &[("kd", "kdrive-synthetic-token")], "kd-ab");
        assert!(conf.contains("remote = kd:Common/AB\n"), "{conf}");
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        let servers = vec![sftp(serde_json::json!({ "initial_path": "/srv/ab" }))];
        let (outcome, conf) = export_with_passwords(&servers, &[("nas", "secret")], "sftp-ab");
        assert!(conf.contains("remote = nas:/srv/ab\n"), "{conf}");
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    }

    /// A crypt overlay over a kDrive folder rclone's encoding renames is not
    /// written, and a crypt remote over such a folder is not imported: either
    /// way rclone would encrypt in a folder AeroFTP never reads.
    #[test]
    fn kdrive_crypt_over_a_folder_rclone_renames_is_refused_both_ways() {
        let servers = vec![kdrive_server(
            "kd",
            Some(serde_json::json!({
                "drive_id": "12345",
                "rcloneCryptEnabled": true,
                "rcloneCryptOverlayScope": "/ vault",
                "rcloneCryptPassword": "synthetic-crypt-secret",
            })),
        )];
        let (outcome, conf) =
            export_with_passwords(&servers, &[("kd", "kdrive-synthetic-token")], "kd-crypt");
        assert!(!conf.contains("type = crypt"), "{conf}");
        assert!(
            outcome
                .skipped
                .iter()
                .any(|s| s.name == "kd" && s.reason.contains("kdrive encoding")),
            "{:?}",
            outcome.skipped
        );

        let base = kdrive_conf(&format!(
            "drive_id = 12345\nroot_folder_id = 1\ntoken = {KD_TOKEN}\n"
        ));
        let conf = format!("{base}\n[sec]\ntype = crypt\nremote = kd:/ Docs/vault\n");
        let result = import_text(&conf, "kd-crypt-import");
        assert!(
            skip_reason(&result, "sec").contains("encoding"),
            "{:?}",
            result.skipped
        );
    }

    /// The same for Dosya, whose encoding also writes quotes and angle
    /// brackets another way. An overlay over a plain name goes both ways.
    #[test]
    fn dosya_crypt_over_a_folder_rclone_renames_is_refused_both_ways() {
        for (folder, kept) in [("team's vault", false), ("vault", true)] {
            let options = serde_json::json!({
                "bucket": "ws_team",
                "rcloneCryptEnabled": true,
                "rcloneCryptOverlayScope": format!("/{folder}"),
                "rcloneCryptPassword": "synthetic-crypt-secret",
            });
            let servers = vec![api_key_server(
                "ds",
                "dosya",
                "api.dosya.dev",
                "api-key",
                Some(options),
            )];
            let (outcome, conf) =
                export_with_passwords(&servers, &[("ds", "dos_plain")], "ds-crypt");
            assert_eq!(conf.contains("type = crypt"), kept, "{folder}: {conf}");
            assert_eq!(
                outcome
                    .skipped
                    .iter()
                    .any(|s| s.name == "ds" && s.reason.contains("dosya encoding")),
                !kept,
                "{folder}: {:?}",
                outcome.skipped
            );
            let conf = format!(
                "[ds]\ntype = dosya\napi_key = dos_plain\nworkspace_id = ws_team\n\n\
                 [sec]\ntype = crypt\nremote = ds:{folder}\n"
            );
            let result = import_text(&conf, "ds-crypt-import");
            assert_eq!(
                result.servers.iter().any(|s| s.name == "sec"),
                kept,
                "{folder}: {:?}",
                result.skipped
            );
            if !kept {
                assert!(skip_reason(&result, "sec").contains("encoding"));
            }
        }
    }

    /// A start folder travels as a generated `<name>-path` alias over the
    /// root remote; the import folds it back, so one profile opens in the
    /// folder and the base remote stays at the drive root.
    #[test]
    fn kdrive_start_path_alias_folds_back() {
        let servers = vec![kdrive_server(
            "kd",
            Some(serde_json::json!({
                "drive_id": "12345",
                "initial_path": "/Docs/2026",
            })),
        )];
        let (outcome, conf) =
            export_with_passwords(&servers, &[("kd", "kdrive-synthetic-token")], "kd-alias");
        assert_eq!(outcome.exported, 2, "{conf}");
        assert!(conf.contains("root_folder_id = 1\n"), "{conf}");
        assert!(conf.contains("remote = kd:Docs/2026\n"), "{conf}");

        let result = import_text(&conf, "kd-alias");
        assert_eq!(
            result.servers.len(),
            1,
            "the generated alias folds into its base profile"
        );
        let kd = imported(&result, "kd");
        assert_eq!(kd.protocol.as_deref(), Some("kdrive"));
        assert_eq!(kd.initial_path.as_deref(), Some("/Docs/2026"));
        assert_eq!(kd.credential.as_deref(), Some("kdrive-synthetic-token"));
    }

    #[test]
    fn test_export_rclone_filen_without_api_key_emits_guidance_comment() {
        // #128-D: rclone's `filen` backend marks `api_key` Required and cannot
        // derive it from the password. A Filen profile saved with only
        // email+password (no Filen CLI API Key) must export `type = filen` +
        // email + password PLUS a guidance comment, NEVER a half-remote with a
        // missing api_key that fails at use with "input too short".
        let servers = vec![RcloneExportServer {
            id: "filen-noapikey".to_string(),
            name: "filen-noapikey".to_string(),
            host: "filen.io".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("filen".to_string()),
            options: None,
            provider_id: Some("filen".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("filen-noapikey".to_string(), "S3cr3tPass!".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-filen-noapikey.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(conf.contains("type = filen"), "missing type:\n{conf}");
        assert!(
            conf.contains("email = me@example.com"),
            "missing email:\n{conf}"
        );
        assert!(
            conf.contains("password = ") && !conf.contains("password = S3cr3tPass!"),
            "password must be present and obscured:\n{conf}"
        );
        // No api_key value line, but a guidance comment must appear.
        let has_real_api_key_line = conf
            .lines()
            .any(|l| l.trim_start().starts_with("api_key ="));
        assert!(
            !has_real_api_key_line,
            "must NOT emit a broken api_key line:\n{conf}"
        );
        assert!(
            conf.contains("# api_key required but unavailable"),
            "must emit the api_key guidance comment:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_onedrive_emits_drive_id_and_type() {
        // #128-D: rclone's `onedrive` backend needs `drive_id` + `drive_type`
        // (it fails at use with "unable to get drive_id and drive_type"). AeroFTP
        // captures both at connect and the bridge injects them into options; the
        // export arm must emit them verbatim.
        let servers = vec![RcloneExportServer {
            id: "onedrive-acct".to_string(),
            name: "onedrive-acct".to_string(),
            host: "graph.microsoft.com".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("onedrive".to_string()),
            options: Some(serde_json::json!({
                "drive_id": "D980DD4FB1784A97",
                "drive_type": "personal",
                "__aeroftp_oauth_token": "{\"access_token\":\"tok\",\"token_type\":\"Bearer\"}",
                "__aeroftp_oauth_client_id": "cid",
                "__aeroftp_oauth_client_secret": "csec",
            })),
            provider_id: Some("onedrive".to_string()),
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-export-onedrive.conf");
        export_rclone(&servers, &HashMap::new(), &tmp).expect("export");
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(conf.contains("type = onedrive"), "type:\n{conf}");
        assert!(
            conf.contains("drive_id = D980DD4FB1784A97"),
            "must emit drive_id:\n{conf}"
        );
        assert!(
            conf.contains("drive_type = personal"),
            "must emit drive_type:\n{conf}"
        );
    }

    #[test]
    fn test_import_rclone_filen_reveals_real_rclone_obscured() {
        // The obscured values below were produced by the real rclone binary
        // (`rclone obscure`), so this pins our reveal codec to rclone's actual
        // output for the `filen` backend's IsPassword fields.
        let conf = "\
[filen-real]
type = filen
email = real@example.com
password = MohwAn6swmCQmBhRD-iaWciNBrBXM-ph2axM
api_key = 4BVmu-SCRQai2-0-hucKgbeyzH6-uqexma-skpRs4Kk
";
        let path = tmp_write(conf, "aeroftp-test-import-filen-real.conf");
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let filen = result
            .servers
            .iter()
            .find(|s| s.protocol.as_deref() == Some("filen"))
            .expect("filen server present");
        assert_eq!(filen.username, "real@example.com");
        assert_eq!(filen.credential.as_deref(), Some("TestPass123"));
        assert_eq!(
            filen
                .options
                .as_ref()
                .and_then(|o| o.get("filen_api_key"))
                .and_then(|v| v.as_str()),
            Some("fake-api-key-abc"),
        );
    }

    #[test]
    fn test_export_rclone_backblaze_key_is_plaintext() {
        // AeroFTP's native Backblaze protocol exports to rclone's `b2` backend.
        // `key` is NOT an rclone IsPassword field, so it must be emitted plain
        // (verified against `rclone config providers`: b2.key IsPassword=false).
        let servers = vec![RcloneExportServer {
            id: "b2-acct".to_string(),
            name: "b2-acct".to_string(),
            host: "api.backblazeb2.com".to_string(),
            port: 443,
            username: "0011deadbeef".to_string(),
            protocol: Some("backblaze".to_string()),
            options: Some(serde_json::json!({ "bucket": "my-bucket" })),
            provider_id: Some("backblaze-native".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("b2-acct".to_string(), "K001abcdEFG키".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-b2.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(conf.contains("type = b2"), "missing type:\n{conf}");
        assert!(
            conf.contains("account = 0011deadbeef"),
            "missing account:\n{conf}"
        );
        assert!(
            conf.contains("key = K001abcdEFG키"),
            "b2 key must be emitted plain, not obscured:\n{conf}"
        );
    }

    /// rclone writes these secrets plain (none is `IsPassword` in v1.75.1), so
    /// the import must store them as they are. They used to go through the
    /// reveal codec, and a value that happens to decode came back as a few
    /// bytes of noise, stored with no error or warning. Among random keys of
    /// each shape, that is 0.03% of AWS secret keys and 0.4% of B2
    /// application keys. The values below are such keys. Real 88-character
    /// Azure keys almost never decode, but the field was read the same way,
    /// so a shorter padded one stands in.
    #[test]
    fn test_import_rclone_reads_plain_secrets_verbatim() {
        let aws = "ouaVyjxSEguS+NiX/v56YGxMK4/J/lodDY+S/On5";
        let azure = "iUSqbsCq1b4r8llxjuIJDCkAT8YhG3eK+hUtI5D113g=";
        let swift = "0M5gBRXoIPaqWVKLxLethR6aS2Nlr0nz";
        let b2 = "K005ACpVVct0jQ2rTOZSGY64zPV3rB8";
        for value in [aws, azure, swift, b2] {
            assert!(
                matches!(reveal_obscured(value), Ok(ref r) if !r.is_empty()),
                "{value} no longer decodes, so it no longer tests anything"
            );
        }
        let conf = format!(
            "\
[aws]
type = s3
provider = AWS
access_key_id = AKIAEXAMPLE
secret_access_key = {aws}

[az]
type = azureblob
account = demoaccount
key = {azure}

[sw]
type = swift
auth = https://auth.example.com/v3
user = demo
key = {swift}

[b2]
type = b2
account = 0051234567890ab0000000001
key = {b2}
"
        );
        let path = tmp_write(
            &conf,
            &format!(
                "aeroftp-test-import-plain-secrets-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        for (name, expected) in [("aws", aws), ("az", azure), ("sw", swift), ("b2", b2)] {
            let server = result
                .servers
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} not imported: {:?}", result.skipped.len()));
            assert_eq!(server.credential.as_deref(), Some(expected), "{name}");
        }
    }

    /// Every field rclone marks `IsPassword` (v1.75.1) is revealed the way
    /// rclone reveals it. A value rclone could not reveal used to be stored as
    /// the secret itself, or, in the standard alphabet, revealed anyway: now
    /// the profile imports without it and the import report says which field.
    /// A value rclone did obscure still reveals, in every one of them.
    #[test]
    fn test_import_rclone_reveals_every_password_field_strictly() {
        // `rclone obscure TestPass123` (rclone v1.75.1), and the same bytes in
        // the standard base64 alphabet, which rclone's Reveal refuses.
        let good = "ANMkm3ZpMPvnz_0z5dZ-68G17MaOiI2s3wiL";
        let std_alphabet = "ANMkm3ZpMPvnz/0z5dZ+68G17MaOiI2s3wiL";
        let remotes = |value: &str| {
            format!(
                "\
[ftp]
type = ftp
host = ftp.example.com
user = demo
pass = {value}

[sftp]
type = sftp
host = sftp.example.com
user = demo
pass = {value}

[dav]
type = webdav
url = https://dav.example.com/remote.php/dav/files/demo
user = demo
pass = {value}

[mega]
type = mega
user = me@example.com
pass = {value}

[filen]
type = filen
email = me@example.com
password = {value}
api_key = {value}

[koofr]
type = koofr
user = me@example.com
password = {value}

[opendrive]
type = opendrive
username = me@example.com
password = {value}

[vault]
type = crypt
remote = ftp:/vault
password = {value}
password2 = {value}
"
            )
        };
        let import = |conf: String, tag: &str| {
            let path = tmp_write(
                &conf,
                &format!(
                    "aeroftp-test-import-strict-{tag}-{}.conf",
                    std::process::id()
                ),
            );
            let result = import_rclone(&path).unwrap();
            std::fs::remove_file(&path).ok();
            result
        };
        let secrets = |s: &ServerProfileExport| -> Vec<Option<String>> {
            let opt = |k: &str| {
                s.options
                    .as_ref()
                    .and_then(|o| o.get(k))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            };
            match s.name.as_str() {
                "filen" => vec![s.credential.clone(), opt("filen_api_key")],
                "vault" => vec![opt("rcloneCryptPassword"), opt("rcloneCryptPassword2")],
                _ => vec![s.credential.clone()],
            }
        };
        let names = [
            "ftp",
            "sftp",
            "dav",
            "mega",
            "filen",
            "koofr",
            "opendrive",
            "vault",
        ];

        let result = import(remotes(good), "good");
        assert!(result.warnings.is_empty(), "{:?}", result.warnings.len());
        for name in names {
            let server = result.servers.iter().find(|s| s.name == name).expect(name);
            for secret in secrets(server) {
                assert_eq!(secret.as_deref(), Some("TestPass123"), "{name}");
            }
        }

        for (tag, bad) in [("plain", "S3cr3tPass!"), ("std", std_alphabet)] {
            let result = import(remotes(bad), tag);
            // A crypt remote with an unreadable password is not imported at
            // all: an overlay without its key would decrypt nothing.
            let vault = result
                .skipped
                .iter()
                .find(|s| s.name == "vault")
                .unwrap_or_else(|| panic!("vault still imports ('{bad}')"));
            assert!(vault.reason.contains("password "), "{}", vault.reason);
            for name in names.into_iter().filter(|n| *n != "vault") {
                let server = result
                    .servers
                    .iter()
                    .find(|s| s.name == name)
                    .unwrap_or_else(|| panic!("{name} still imports ('{bad}')"));
                for secret in secrets(server) {
                    assert_eq!(secret, None, "{name}: '{bad}' is not a password");
                }
                let warning = result
                    .warnings
                    .iter()
                    .find(|w| w.name == name)
                    .unwrap_or_else(|| panic!("{name}: no warning for '{bad}'"));
                assert!(
                    warning.reason.contains("imported without"),
                    "{name}: {}",
                    warning.reason
                );
            }
            let filen = result.warnings.iter().find(|w| w.name == "filen").unwrap();
            assert!(
                filen.reason.contains("password") && filen.reason.contains("api_key"),
                "both filen fields are named: {}",
                filen.reason
            );
        }
    }

    /// AeroFTP's own export wrote S3 `secret_access_key` and the Azure `key`
    /// obscured from its first rclone export (v3.4.7) until v3.7.6, and the
    /// Swift `key` until v4.0.5, although rclone keeps those fields plain. A
    /// file from those versions says so in its header, and its keys are the
    /// obscured ones: they must still import as the keys. The values below are
    /// `rclone obscure` output (v1.75.1) for the keys in the assertions, and
    /// the layout is the one v3.7.4 wrote.
    #[test]
    fn test_import_rclone_reveals_keys_an_older_aeroftp_export_obscured() {
        let aws = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let aws_obscured =
            "bgeHgvsu5PV96aZcpunIFC5EDvmaaHeNaaE7wuo2T7_GycW7y1zEI7a6f5iYPOi7Ropnc73qzcw";
        let azure = "Eby8vdM02xNOcqFLqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";
        let azure_obscured = "1aRH1kFnoBoRaUGK3K355gqn9cNXBgPNPS6nv13pJxOiiWO_ifHHQSDj8L3PLoGSjbs56nhq2oWmBu7NuQiHw09ECJsr_B6xh6CamylBVCinNhd4BMZKCnYVdnGZmmSqcODKPg8Lmfk";
        let swift = "148%BlomPass";
        let swift_obscured = "mTBDHNVmUspfrftDRi3tmN1Seri-0wMt2o6lKQ";
        let file = |header: &str| {
            format!(
                "{header}\
[aws]
type = s3
provider = AWS
access_key_id = AKIAIOSFODNN7EXAMPLE
secret_access_key = {aws_obscured}
region = us-east-1

[az]
type = azureblob
account = demoaccount
key = {azure_obscured}

[sw]
type = swift
user = demo
key = {swift_obscured}
auth = https://auth.example.com/v3

"
            )
        };
        let import = |conf: String, tag: &str| {
            let path = tmp_write(
                &conf,
                &format!(
                    "aeroftp-test-import-old-export-{tag}-{}.conf",
                    std::process::id()
                ),
            );
            let result = import_rclone(&path).unwrap();
            std::fs::remove_file(&path).ok();
            result
        };
        let key_of = |result: &RcloneImportResult, name: &str| {
            result
                .servers
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} not imported"))
                .credential
                .clone()
        };
        let header = |exported: &str| {
            format!("# Generated by AeroFTP - https://aeroftp.app\n# Exported: {exported}\n\n")
        };

        // v3.7.4: all three written obscured. Each reveal is reported, since
        // a key edited into such a file later can decode too.
        let old = import(file(&header("2026-05-07T19:22:19Z")), "v374");
        assert_eq!(key_of(&old, "aws").as_deref(), Some(aws));
        assert_eq!(key_of(&old, "az").as_deref(), Some(azure));
        assert_eq!(key_of(&old, "sw").as_deref(), Some(swift));
        for (name, field) in [("aws", "secret_access_key"), ("az", "key"), ("sw", "key")] {
            let note = old
                .warnings
                .iter()
                .find(|w| w.name == name)
                .unwrap_or_else(|| panic!("{name}: the reveal is not reported"));
            assert!(
                note.reason.starts_with(&format!("{field} was revealed")),
                "{}",
                note.reason
            );
        }

        // Between v3.7.6 and v4.0.5 only the Swift key was still obscured.
        let mid = import(file(&header("2026-06-01T08:00:00Z")), "v400");
        assert_eq!(key_of(&mid, "sw").as_deref(), Some(swift));
        assert_eq!(key_of(&mid, "aws").as_deref(), Some(aws_obscured));
        let aws_note = mid
            .warnings
            .iter()
            .find(|w| w.name == "aws")
            .expect("an S3 key that reads as obscured, in a file after the fix, is flagged");
        assert!(
            aws_note.reason.contains("secret_access_key"),
            "{}",
            aws_note.reason
        );

        // A file that is not an AeroFTP export: rclone would send these values
        // as they are, and so they are kept, with no note.
        let foreign = import(file(""), "foreign");
        assert_eq!(key_of(&foreign, "aws").as_deref(), Some(aws_obscured));
        assert_eq!(key_of(&foreign, "sw").as_deref(), Some(swift_obscured));
        assert!(foreign.warnings.is_empty());
    }

    /// rclone keeps the AeroFTP header when it rewrites a file, so an old
    /// export used as rclone.conf can hold a key fixed later in plain text
    /// (`rclone config update`). The file below is what rclone v1.75.1 wrote
    /// after `rclone config update aws secret_access_key=K005...` on a v3.7.4
    /// export: the S3 key is plain, a B2-shaped key that decodes to a few
    /// bytes, and the Swift key is still the obscured one.
    #[test]
    fn test_import_rclone_keeps_a_plain_key_edited_into_an_old_aeroftp_export() {
        let conf = "\
# Generated by AeroFTP - https://aeroftp.app
# Exported: 2026-05-07T19:22:19Z
[aws]
type = s3
provider = AWS
access_key_id = AKIAIOSFODNN7EXAMPLE
secret_access_key = K00500UrPoPrwM702BIqoNhg9L3LlqY
region = us-east-1

[sw]
type = swift
user = demo
key = mTBDHNVmUspfrftDRi3tmN1Seri-0wMt2o6lKQ
auth = https://auth.example.com/v3
";
        assert!(
            matches!(reveal_rclone_password("K00500UrPoPrwM702BIqoNhg9L3LlqY"), Ok(ref r) if !r.is_empty()),
            "the edited key must still decode, or this tests nothing"
        );
        let path = tmp_write(
            conf,
            &format!("aeroftp-test-import-rewritten-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let key_of = |name: &str| {
            result
                .servers
                .iter()
                .find(|s| s.name == name)
                .unwrap()
                .credential
                .clone()
        };
        assert_eq!(
            key_of("aws").as_deref(),
            Some("K00500UrPoPrwM702BIqoNhg9L3LlqY")
        );
        assert_eq!(key_of("sw").as_deref(), Some("148%BlomPass"));
        assert!(result
            .warnings
            .iter()
            .any(|w| w.name == "sw" && w.reason.starts_with("key was revealed")));
    }

    /// From this version on the header names the AeroFTP version, which says
    /// for certain whether a field was written obscured. A header whose date
    /// does not parse says nothing, and the file is read as any rclone.conf.
    /// An old export holding an obscured empty key imports without one.
    #[test]
    fn test_import_rclone_reads_the_aeroftp_version_and_distrusts_a_bad_date() {
        let aws_obscured =
            "bgeHgvsu5PV96aZcpunIFC5EDvmaaHeNaaE7wuo2T7_GycW7y1zEI7a6f5iYPOi7Ropnc73qzcw";
        let import = |header: &str, secret: &str, tag: &str| {
            let conf = format!(
                "{header}[aws]\ntype = s3\nprovider = AWS\naccess_key_id = AKIA\nsecret_access_key = {secret}\n"
            );
            let path = tmp_write(
                &conf,
                &format!(
                    "aeroftp-test-import-version-{tag}-{}.conf",
                    std::process::id()
                ),
            );
            let result = import_rclone(&path).unwrap();
            std::fs::remove_file(&path).ok();
            result
        };
        let key = |r: &RcloneImportResult| r.servers[0].credential.clone();

        // Written by a version that keeps the key plain: as it is, no note,
        // whatever the date says.
        let current = import(
            "# Generated by AeroFTP 4.2.1 - https://aeroftp.app\n# Exported: 2026-04-20T10:00:00Z\n\n",
            aws_obscured,
            "current",
        );
        assert_eq!(key(&current).as_deref(), Some(aws_obscured));
        assert!(current.warnings.is_empty());

        // A pre-bump build writes 4.2.0 in the header. That line still names
        // the AeroFTP version, so the key is kept as written.
        let pre_bump = import(
            "# Generated by AeroFTP 4.2.0 - https://aeroftp.app\n# Exported: 2026-04-20T10:00:00Z\n\n",
            aws_obscured,
            "pre-bump",
        );
        assert_eq!(key(&pre_bump).as_deref(), Some(aws_obscured));
        assert!(pre_bump.warnings.is_empty());

        // Written by 3.7.4, whatever the date says: revealed.
        let old = import(
            "# Generated by AeroFTP 3.7.4 - https://aeroftp.app\n# Exported: 2026-09-01T10:00:00Z\n\n",
            aws_obscured,
            "old",
        );
        assert_eq!(
            key(&old).as_deref(),
            Some("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY")
        );

        // No version and a date that does not parse: nothing to go by.
        let bad_date = import(
            "# Generated by AeroFTP - https://aeroftp.app\n# Exported: yesterday\n\n",
            aws_obscured,
            "bad-date",
        );
        assert_eq!(key(&bad_date).as_deref(), Some(aws_obscured));
        assert!(bad_date.warnings.is_empty());

        // `obscure("")` in a file that obscured the key: an empty key.
        let empty = import(
            "# Generated by AeroFTP - https://aeroftp.app\n# Exported: 2026-05-07T19:22:19Z\n\n",
            "NwRHnkk6Illbhv8J59q1OQ",
            "empty",
        );
        assert_eq!(key(&empty), None);
        assert!(
            empty.warnings[0].reason.contains("empty"),
            "{}",
            empty.warnings[0].reason
        );
    }

    /// A 22-character clear key under an old header reveals to empty, the same
    /// as `obscure("")`. It is dropped, and the note does not claim it was an
    /// obscured empty value.
    #[test]
    fn test_import_rclone_names_why_a_22_character_clear_key_is_dropped() {
        let clear = "A".repeat(22);
        assert!(
            reveal_rclone_password(&clear).unwrap().is_empty(),
            "a 22-character rclone-alphabet key reveals to empty, or this tests nothing"
        );
        let conf = format!(
            "# Generated by AeroFTP 3.7.4 - https://aeroftp.app\n\
             # Exported: 2026-09-01T10:00:00Z\n\n\
             [aws]\ntype = s3\nprovider = AWS\naccess_key_id = AKIA\n\
             secret_access_key = {clear}\n"
        );
        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-import-22char-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert!(result.servers[0].credential.is_none());
        let reason = &result.warnings[0].reason;
        assert!(
            reason.contains("22 characters"),
            "the note must name the length, got: {reason}"
        );
        assert!(
            !reason.contains("obscured empty value"),
            "the note must not call a clear key an obscured empty value, got: {reason}"
        );
        assert!(!reason.contains(&clear));
    }

    /// A clear key short enough that its reveal is one printable byte used to
    /// be stored as that byte. It is kept as written, with a note.
    #[test]
    fn test_import_rclone_keeps_a_short_clear_key_that_reveals() {
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let clear = alphabet.iter().find_map(|&last| {
            let mut key = "A".repeat(22);
            key.push(last as char);
            let Ok(revealed) = reveal_rclone_password(&key) else {
                return None;
            };
            (revealed.len() == 1 && revealed.bytes().all(|b| (0x21..=0x7e).contains(&b)))
                .then_some(key)
        });
        let clear = clear.expect("a 23-character key that reveals to one printable byte");
        let conf = format!(
            "# Generated by AeroFTP 3.7.4 - https://aeroftp.app\n\
             # Exported: 2026-09-01T10:00:00Z\n\n\
             [aws]\ntype = s3\nprovider = AWS\naccess_key_id = AKIA\n\
             secret_access_key = {clear}\n"
        );
        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-import-short-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(
            result.servers[0].credential.as_deref(),
            Some(clear.as_str())
        );
        let reason = &result.warnings[0].reason;
        assert!(
            reason.contains("kept as written"),
            "a too-short reveal must be noted, got: {reason}"
        );
        assert!(
            !reason.contains("was revealed:"),
            "the short key must not be accepted as revealed, got: {reason}"
        );
    }

    /// A real Swift password from before 4.0.5 that contains a space stays
    /// obscured, and the import says so instead of dropping the note.
    #[test]
    fn test_import_rclone_notes_a_swift_password_whose_reveal_has_a_space() {
        let obscured = obscure_password("pass word").expect("obscure");
        let revealed = reveal_rclone_password(&obscured).expect("reveal");
        assert!(
            revealed.contains(' '),
            "the fixture must reveal to a password with a space, got {revealed:?}"
        );
        let conf = format!(
            "# Generated by AeroFTP 4.0.4 - https://aeroftp.app\n\
             # Exported: 2026-09-01T10:00:00Z\n\n\
             [sw]\ntype = swift\nuser = demo\nkey = {obscured}\n\
             auth = https://auth.example.com/v3\n"
        );
        let path = tmp_write(
            &conf,
            &format!(
                "aeroftp-test-import-swift-space-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(
            result.servers[0].credential.as_deref(),
            Some(obscured.as_str())
        );
        let reason = &result.warnings[0].reason;
        assert!(
            reason.contains("kept as written") && reason.contains("space"),
            "got: {reason}"
        );
        assert!(!reason.contains("pass word"));
    }

    /// The export header names the version, which the import reads back.
    #[test]
    fn test_export_rclone_header_names_the_aeroftp_version() {
        let (_, conf) = export_to_string(&[export_server("f", "ftp", None)], "version-header");
        let header = format!(
            "# Generated by AeroFTP {} - https://aeroftp.app\n",
            env!("CARGO_PKG_VERSION")
        );
        assert!(conf.starts_with(&header), "{conf}");
        assert!(
            conf.contains("# Use rclone 1.76.0 or newer: https://github.com/rclone/rclone/security/advisories\n"),
            "{conf}"
        );
        let export = aeroftp_export_header(&conf).expect("recognised as an AeroFTP export");
        assert_eq!(
            export.version,
            parse_aeroftp_version(env!("CARGO_PKG_VERSION"))
        );
        assert!(export.version.is_some() && export.exported.is_some());
    }

    /// A crypt remote whose password or salt rclone could not reveal is not
    /// imported. An unreadable salt used to be dropped, which selects rclone's
    /// default salt with the overlay enabled: a wrong key and no error. An
    /// omitted salt, or `obscure("")`, is rclone's default salt and imports.
    #[test]
    fn test_import_rclone_skips_a_crypt_remote_with_an_unreadable_secret() {
        let password = "I0foQLrVcrxA3fTR32MLs51K2uCFdW1sgw"; // rclone obscure topsecret
        let empty = "NwRHnkk6Illbhv8J59q1OQ"; // rclone obscure ""
        let conf = format!(
            "\
[base]
type = sftp
host = sftp.example.com
user = demo

[plain-salt]
type = crypt
remote = base:/a
password = {password}
password2 = saltsecret

[plain-password]
type = crypt
remote = base:/b
password = topsecret

[empty-password]
type = crypt
remote = base:/c
password = {empty}

[default-salt]
type = crypt
remote = base:/d
password = {password}
password2 = {empty}
"
        );
        let path = tmp_write(
            &conf,
            &format!(
                "aeroftp-test-import-crypt-unreadable-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();

        for (name, field) in [
            ("plain-salt", "password2"),
            ("plain-password", "password"),
            ("empty-password", "password"),
        ] {
            assert!(
                !result.servers.iter().any(|s| s.name == name),
                "{name} must not import"
            );
            let skipped = result
                .skipped
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} not reported"));
            assert!(
                skipped.reason.contains(&format!("{field} ")),
                "{name}: {}",
                skipped.reason
            );
            assert!(
                !skipped.reason.contains("saltsecret") && !skipped.reason.contains("topsecret")
            );
        }
        let default_salt = result
            .servers
            .iter()
            .find(|s| s.name == "default-salt")
            .expect("an obscured empty salt is rclone's default salt");
        let opts = default_salt.options.as_ref().unwrap();
        assert_eq!(opts["rcloneCryptPassword"], "topsecret");
        assert!(opts.get("rcloneCryptPassword2").is_none());
        assert!(result.servers.iter().any(|s| s.name == "base"));
    }

    /// rclone's `obscure.Reveal` decodes with Go's `RawURLEncoding`, which
    /// ignores the discarded low bits of the last symbol: rclone v1.75.1
    /// reveals the value below, the real `rclone obscure TestPass12` output
    /// with its final symbol changed in those bits only, as `TestPass12`. A
    /// value that reveals to nothing is reported rather than dropped.
    #[test]
    fn test_import_rclone_reveals_as_rclone_does_and_reports_an_empty_password() {
        let conf = "\
[trailing-bits]
type = ftp
host = ftp.example.com
user = demo
pass = qYdmOWprn6ieRZz_gEOedn17FVXSDmM7bHN

[empty]
type = ftp
host = ftp.example.com
user = demo
pass = NwRHnkk6Illbhv8J59q1OQ
";
        let path = tmp_write(
            conf,
            &format!(
                "aeroftp-test-import-reveal-edges-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let server = |name: &str| result.servers.iter().find(|s| s.name == name).unwrap();
        assert_eq!(
            server("trailing-bits").credential.as_deref(),
            Some("TestPass12")
        );
        assert_eq!(server("empty").credential, None);
        let note = result
            .warnings
            .iter()
            .find(|w| w.name == "empty")
            .expect("warned");
        assert!(
            note.reason.contains("pass reveals to an empty value"),
            "{}",
            note.reason
        );
        assert!(!result.warnings.iter().any(|w| w.name == "trailing-bits"));
    }

    /// A Cloudinary or ImageKit remote without the key AeroFTP signs with
    /// imports without a credential, and says so.
    #[test]
    fn test_import_rclone_reports_api_key_providers_without_their_secret() {
        let conf = "\
[cl]
type = cloudinary
cloud_name = demo-cloud
api_key = 1

[ik]
type = imagekit
endpoint = https://ik.imagekit.io/demo_id
";
        let path = tmp_write(
            conf,
            &format!(
                "aeroftp-test-import-api-key-no-secret-{}.conf",
                std::process::id()
            ),
        );
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        for (name, field) in [("cl", "api_secret"), ("ik", "private_key")] {
            assert!(
                result.servers.iter().any(|s| s.name == name),
                "{name} imports"
            );
            let note = result
                .warnings
                .iter()
                .find(|w| w.name == name)
                .unwrap_or_else(|| panic!("{name}: no warning"));
            assert!(note.reason.contains(field), "{name}: {}", note.reason);
        }
    }

    /// #128-D: `aeroftp_token_to_rclone` is the exact inverse of
    /// `rclone_token_to_aeroftp`. An rclone token blob converted into AeroFTP's
    /// `StoredTokens` shape and back must preserve every field, so an exported
    /// remote carries the same credentials rclone produced.
    #[test]
    fn test_token_conversion_roundtrips_both_ways() {
        let rclone_blob = r#"{
            "access_token": "ya29.aShortLived",
            "token_type": "Bearer",
            "refresh_token": "1//04longLivedRefresh",
            "expiry": "2030-06-01T08:30:00Z"
        }"#;
        let aero = rclone_token_to_aeroftp(rclone_blob).expect("rclone -> aero");
        let back = aeroftp_token_to_rclone(&aero).expect("aero -> rclone");
        let parsed: serde_json::Value = serde_json::from_str(&back).unwrap();
        assert_eq!(parsed["access_token"], "ya29.aShortLived");
        assert_eq!(parsed["token_type"], "Bearer");
        assert_eq!(parsed["refresh_token"], "1//04longLivedRefresh");
        // 2030-06-01T08:30:00Z survives the Unix round-trip.
        assert_eq!(parsed["expiry"], "2030-06-01T08:30:00Z");
    }

    /// A `StoredTokens` value with no usable access token must not produce a
    /// token line (the export arm then emits the reconnect guidance instead).
    #[test]
    fn test_aeroftp_token_to_rclone_rejects_empty_access() {
        assert!(aeroftp_token_to_rclone(r#"{"access_token":""}"#).is_none());
        assert!(aeroftp_token_to_rclone(r#"{"refresh_token":"r"}"#).is_none());
    }

    /// #128-D: every OAuth-token provider exports a USABLE rclone remote when
    /// the export path injected the token + BYO client_id/secret, and the token
    /// re-imports to the same AeroFTP profile. Drive/Dropbox/OneDrive/Box/
    /// pCloud/Yandex share the same code path; the table pins each backend type.
    #[test]
    fn test_export_rclone_oauth_providers_roundtrip() {
        let cases = [
            ("googledrive", "drive"),
            ("dropbox", "dropbox"),
            ("onedrive", "onedrive"),
            ("box", "box"),
            ("pcloud", "pcloud"),
            ("yandexdisk", "yandex"),
            ("zohoworkdrive", "zoho"),
        ];
        // The injected token is AeroFTP's StoredTokens shape (Unix expires_at).
        let stored_tokens = r#"{"access_token":"acc-123","refresh_token":"ref-456","expires_at":1893499200,"token_type":"Bearer","scopes":[]}"#;
        for (protocol, rclone_type) in cases {
            let servers = vec![RcloneExportServer {
                id: format!("{}-acct", protocol),
                name: format!("{}-acct", protocol),
                host: "example.com".to_string(),
                port: 443,
                username: "me@example.com".to_string(),
                protocol: Some(protocol.to_string()),
                options: Some(serde_json::json!({
                    "__aeroftp_oauth_token": stored_tokens,
                    "__aeroftp_oauth_client_id": "client-id-xyz",
                    "__aeroftp_oauth_client_secret": "client-secret-xyz",
                    // Only zoho reads these two; the others ignore them. Zoho
                    // is skipped without a root_folder_id, and this table is
                    // about the backend type each protocol writes.
                    "region": "us",
                    "root_folder_id": "space-1",
                })),
                provider_id: Some(protocol.to_string()),
            }];
            let passwords = HashMap::new();
            let tmp = std::env::temp_dir().join(format!("aeroftp-test-oauth-{}.conf", protocol));
            export_rclone(&servers, &passwords, &tmp).expect("should export");
            let conf = std::fs::read_to_string(&tmp).expect("read conf");
            std::fs::remove_file(&tmp).ok();

            assert!(
                conf.contains(&format!("type = {}", rclone_type)),
                "{protocol}: expected rclone type {rclone_type}:\n{conf}"
            );
            assert!(
                conf.contains("client_id = client-id-xyz"),
                "{protocol}: client_id must be emitted:\n{conf}"
            );
            assert!(
                conf.contains("client_secret = client-secret-xyz"),
                "{protocol}: client_secret must be emitted:\n{conf}"
            );
            assert!(
                conf.contains("token = ") && conf.contains("acc-123"),
                "{protocol}: token blob must be emitted:\n{conf}"
            );
            // The private injection keys must never leak into the config.
            assert!(
                !conf.contains("__aeroftp_oauth"),
                "{protocol}: private injection keys must not leak:\n{conf}"
            );

            // Re-import recovers the token onto the same protocol.
            let result = import_rclone(&tmp_write(
                &conf,
                &format!("aeroftp-reimport-{}.conf", protocol),
            ))
            .unwrap();
            let server = result
                .servers
                .iter()
                .find(|s| s.protocol.as_deref() == Some(protocol))
                .unwrap_or_else(|| panic!("{protocol}: server must re-import:\n{conf}"));
            let secrets = result
                .provider_secrets
                .get(&server.id)
                .unwrap_or_else(|| panic!("{protocol}: provider_secrets must carry the token"));
            let oauth = secrets.oauth.as_deref().expect("oauth blob present");
            let parsed: serde_json::Value = serde_json::from_str(oauth).unwrap();
            assert_eq!(parsed["access_token"], "acc-123", "{protocol}");
            assert_eq!(parsed["refresh_token"], "ref-456", "{protocol}");
            // BYO app credentials recovered for a fresh-device reconnect.
            assert_eq!(
                secrets.oauth_client_id.as_deref(),
                Some("client-id-xyz"),
                "{protocol}: client_id must round-trip"
            );
            assert_eq!(
                secrets.oauth_client_secret.as_deref(),
                Some("client-secret-xyz"),
                "{protocol}: client_secret must round-trip"
            );
        }
    }

    #[test]
    fn test_zoho_region_maps_between_aeroftp_and_rclone() {
        assert_eq!(zoho_region_to_rclone("us").as_deref(), Some("com"));
        assert_eq!(zoho_region_to_rclone("au").as_deref(), Some("com.au"));
        assert_eq!(zoho_region_to_rclone("cn").as_deref(), Some("com.cn"));
        assert_eq!(zoho_region_to_rclone("eu").as_deref(), Some("eu"));
        assert_eq!(zoho_region_to_rclone("uk").as_deref(), Some("uk"));
        assert_eq!(zoho_region_to_rclone("sa").as_deref(), Some("sa"));
        assert_eq!(zoho_region_to_rclone("ae").as_deref(), Some("ae"));
        assert_eq!(zoho_region_to_rclone("ca"), None);
        assert_eq!(zoho_region_to_rclone("not-a-dc"), None);
        assert_eq!(zoho_region_from_rclone("com"), "us");
        assert_eq!(zoho_region_from_rclone("com.au"), "au");
        assert_eq!(zoho_region_from_rclone("eu"), "eu");
    }

    #[test]
    fn test_export_rclone_zoho_emits_region_and_root_folder() {
        let stored_tokens = r#"{"access_token":"acc-zoho","refresh_token":"ref-zoho","expires_at":1893499200,"token_type":"Zoho-oauthtoken","scopes":[]}"#;
        let servers = vec![RcloneExportServer {
            id: "zoho-eu".to_string(),
            name: "zoho-eu".to_string(),
            host: "workdrive.zoho.eu".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("zohoworkdrive".to_string()),
            options: Some(serde_json::json!({
                "region": "eu",
                "root_folder_id": "4u28602177065ff22426787a6745dba8954eb",
                "__aeroftp_oauth_token": stored_tokens,
                "__aeroftp_oauth_client_id": "cid",
                "__aeroftp_oauth_client_secret": "csec",
            })),
            provider_id: Some("zoho-workdrive".to_string()),
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-export-zoho.conf");
        export_rclone(&servers, &HashMap::new(), &tmp).expect("export");
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(conf.contains("type = zoho"), "type:\n{conf}");
        assert!(conf.contains("region = eu"), "region:\n{conf}");
        assert!(
            conf.contains("root_folder_id = 4u28602177065ff22426787a6745dba8954eb"),
            "root_folder_id:\n{conf}"
        );
        assert!(
            conf.contains("token = ") && conf.contains("acc-zoho"),
            "token:\n{conf}"
        );
        assert!(
            conf.contains("Zoho-oauthtoken"),
            "zoho token_type must be Zoho-oauthtoken:\n{conf}"
        );
        assert!(
            !conf.contains("__aeroftp_oauth"),
            "private keys leaked:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_zoho_rewrites_bearer_token_type() {
        let stored_tokens = r#"{"access_token":"acc-zoho","refresh_token":"ref-zoho","expires_at":1893499200,"token_type":"Bearer","scopes":[]}"#;
        let servers = vec![RcloneExportServer {
            id: "zoho-bearer".to_string(),
            name: "zoho-bearer".to_string(),
            host: "workdrive.zoho.eu".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("zohoworkdrive".to_string()),
            options: Some(serde_json::json!({
                "region": "eu",
                // rclone cannot list a zoho remote without the privatespace id,
                // so the writer refuses a profile that has none: this fixture
                // is about the token type, and needs a profile that gets written.
                "root_folder_id": "space-1",
                "__aeroftp_oauth_token": stored_tokens,
                "__aeroftp_oauth_client_id": "cid",
                "__aeroftp_oauth_client_secret": "csec",
            })),
            provider_id: Some("zoho-workdrive".to_string()),
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-export-zoho-bearer.conf");
        export_rclone(&servers, &HashMap::new(), &tmp).expect("export");
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(
            conf.contains("Zoho-oauthtoken"),
            "Bearer must be rewritten for rclone:\n{conf}"
        );
        assert!(
            !conf.contains("\"token_type\":\"Bearer\""),
            "must not leave Bearer in the rclone token:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_zoho_us_region_becomes_com() {
        let servers = vec![RcloneExportServer {
            id: "zoho-us".to_string(),
            name: "zoho-us".to_string(),
            host: "workdrive.zoho.com".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("zohoworkdrive".to_string()),
            // Same reason as above: without a root_folder_id the profile is
            // skipped, and this test is about the region slug.
            options: Some(serde_json::json!({ "region": "us", "root_folder_id": "space-1" })),
            provider_id: Some("zoho-workdrive".to_string()),
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-export-zoho-us.conf");
        export_rclone(&servers, &HashMap::new(), &tmp).expect("export");
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(
            conf.contains("region = com"),
            "us must map to rclone com:\n{conf}"
        );
        assert!(
            !conf.contains("region = us"),
            "must not emit AeroFTP slug:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_zoho_skips_region_rclone_cannot_address() {
        let servers = vec![RcloneExportServer {
            id: "zoho-ca".to_string(),
            name: "zoho-ca".to_string(),
            host: "workdrive.zohocloud.ca".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("zohoworkdrive".to_string()),
            options: Some(serde_json::json!({ "region": "ca" })),
            provider_id: Some("zoho-workdrive".to_string()),
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-export-zoho-ca.conf");
        std::fs::remove_file(&tmp).ok();
        let outcome = export_rclone(&servers, &HashMap::new(), &tmp).expect("export");
        assert_eq!(
            outcome.exported, 0,
            "unusable zoho remote must not count as exported"
        );
        // Nothing exported, so nothing written: the skip is explained in the
        // outcome the GUI and the CLI list.
        assert!(!tmp.exists(), "must not write a file without a remote");
        assert_eq!(outcome.skipped.len(), 1);
        assert_eq!(outcome.skipped[0].name, "zoho-ca");
        assert!(
            outcome.skipped[0]
                .reason
                .contains("cannot address region 'ca'"),
            "{:?}",
            outcome.skipped
        );
    }

    #[test]
    fn test_import_rclone_zoho_keeps_root_folder_off_the_path() {
        let conf = "\
[MyZohoWD]
type = zoho
region = eu
root_folder_id = fmip966f979e195e64ec78e6846976861eed5
token = {\"access_token\":\"acc\",\"token_type\":\"Zoho-oauthtoken\",\"refresh_token\":\"ref\",\"expiry\":\"2030-01-01T00:00:00Z\"}
";
        let path = tmp_write(conf, "aeroftp-test-import-zoho.conf");
        let result = import_rclone(&path).unwrap();
        std::fs::remove_file(&path).ok();
        let zoho = result
            .servers
            .iter()
            .find(|s| s.protocol.as_deref() == Some("zohoworkdrive"))
            .expect("zoho server present");
        assert!(
            zoho.initial_path.is_none(),
            "root_folder_id must not become initial_path: {:?}",
            zoho.initial_path
        );
        assert_eq!(
            zoho.options
                .as_ref()
                .and_then(|o| o.get("root_folder_id"))
                .and_then(|v| v.as_str()),
            Some("fmip966f979e195e64ec78e6846976861eed5")
        );
        assert_eq!(
            zoho.options
                .as_ref()
                .and_then(|o| o.get("region"))
                .and_then(|v| v.as_str()),
            Some("eu")
        );
    }

    /// The key is derived from a crypt password as it is, spaces included, so
    /// the export must not trim it: rclone would derive another key.
    #[test]
    fn test_export_rclone_crypt_password_is_not_trimmed() {
        let servers = vec![export_server(
            "vault",
            "sftp",
            Some(serde_json::json!({
                "rcloneCryptEnabled": true,
                "rcloneCryptPassword": " pass with spaces ",
                "rcloneCryptPassword2": " salt ",
            })),
        )];
        let (_, conf) = export_to_string(&servers, "crypt-no-trim");
        let value = |key: &str| {
            conf.lines()
                .find_map(|l| l.strip_prefix(&format!("{key} = ")))
                .unwrap_or_else(|| panic!("no {key}:\n{conf}"))
                .to_string()
        };
        assert_eq!(
            reveal_obscured(&value("password")).as_deref(),
            Ok(" pass with spaces ")
        );
        assert_eq!(
            reveal_obscured(&value("password2")).as_deref(),
            Ok(" salt ")
        );

        // Spaces only are a secret too: left out, a salt of spaces would
        // select rclone's default salt.
        let servers = vec![export_server(
            "vault",
            "sftp",
            Some(serde_json::json!({
                "rcloneCryptEnabled": true,
                "rcloneCryptPassword": "   ",
                "rcloneCryptPassword2": "  ",
            })),
        )];
        let (_, conf) = export_to_string(&servers, "crypt-spaces-only");
        let value = |key: &str| {
            conf.lines()
                .find_map(|l| l.strip_prefix(&format!("{key} = ")))
                .unwrap_or_else(|| panic!("no {key}:\n{conf}"))
                .to_string()
        };
        assert_eq!(reveal_obscured(&value("password")).as_deref(), Ok("   "));
        assert_eq!(reveal_obscured(&value("password2")).as_deref(), Ok("  "));
    }

    #[test]
    fn test_export_rclone_crypt_emits_second_section() {
        let servers = vec![RcloneExportServer {
            id: "My NAS".to_string(),
            name: "My NAS".to_string(),
            host: "192.168.1.10".to_string(),
            port: 22,
            username: "admin".to_string(),
            protocol: Some("sftp".to_string()),
            options: Some(serde_json::json!({
                "rcloneCryptEnabled": true,
                "rcloneCryptRemote": "mynas:/encrypted",
                "rcloneCryptOverlayName": "vault",
                "rcloneCryptPassword": "topsecret",
                "rcloneCryptPassword2": "saltsecret",
                "rcloneCryptFilenameEncryption": "standard",
                "rcloneCryptDirectoryNameEncryption": true,
            })),
            provider_id: None,
        }];
        let mut passwords = HashMap::new();
        passwords.insert("My NAS".to_string(), "sftppass".to_string());
        let tmp = std::env::temp_dir().join("aeroftp-test-export-crypt.conf");
        let n = export_rclone(&servers, &passwords, &tmp)
            .expect("export")
            .exported;
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert_eq!(n, 2, "base + crypt remotes:\n{conf}");
        assert!(conf.contains("[My NAS]"), "base section:\n{conf}");
        assert!(conf.contains("type = sftp"), "base type:\n{conf}");
        assert!(conf.contains("[vault]"), "crypt section name:\n{conf}");
        assert!(conf.contains("type = crypt"), "crypt type:\n{conf}");
        assert!(
            conf.contains("remote = My NAS:/encrypted"),
            "crypt remote rewritten to this export's base name:\n{conf}"
        );
        assert!(
            conf.contains("password = ") && !conf.contains("password = topsecret"),
            "crypt password must be obscured:\n{conf}"
        );
        assert!(
            conf.contains("password2 = ") && !conf.contains("password2 = saltsecret"),
            "crypt salt must be obscured:\n{conf}"
        );
        assert!(
            conf.contains("filename_encryption = standard"),
            "filename mode:\n{conf}"
        );
        assert!(
            conf.contains("directory_name_encryption = true"),
            "dir mode:\n{conf}"
        );
    }

    /// A crypt remote `vault` whose base is `base:/enc` imports as one sftp
    /// profile named vault, starting in /enc. Export must not claim the
    /// section `vault` for the crypt remote: that name is the clear profile,
    /// and `rclone sync vault:` has to keep pointing at it. The crypt section
    /// wraps the start-folder alias, the same fallback the root case uses.
    #[test]
    fn test_export_rclone_crypt_in_a_subfolder_does_not_take_the_profile_name() {
        let password = obscure_password("topsecret").expect("obscure");
        let conf = format!(
            "[base]\ntype = sftp\nhost = sftp.example.com\nuser = demo\npass = {password}\n\n\
             [vault]\ntype = crypt\nremote = base:/enc\npassword = {password}\n"
        );
        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-crypt-subfolder-{}.conf", std::process::id()),
        );
        let imported = import_rclone(&path).expect("import");
        std::fs::remove_file(&path).ok();
        let vault = imported
            .servers
            .iter()
            .find(|s| s.name == "vault")
            .expect("profile vault");
        assert_eq!(vault.initial_path.as_deref(), Some("/enc"));
        let mut options = vault.options.clone().unwrap_or_default();
        options
            .as_object_mut()
            .unwrap()
            .insert("initial_path".into(), serde_json::json!("/enc"));
        let servers = vec![RcloneExportServer {
            id: vault.id.clone(),
            name: vault.name.clone(),
            host: vault.host.clone(),
            port: vault.port,
            username: vault.username.clone(),
            protocol: vault.protocol.clone(),
            options: Some(options),
            provider_id: vault.provider_id.clone(),
        }];
        let tmp = std::env::temp_dir().join(format!(
            "aeroftp-test-export-crypt-subfolder-{}.conf",
            std::process::id()
        ));
        let outcome = export_rclone(&servers, &HashMap::new(), &tmp).expect("export");
        let exported = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(
            outcome.skipped.is_empty(),
            "the crypt section must be written, not refused: {:?}\n{exported}",
            outcome.skipped
        );
        assert!(
            exported.contains("type = crypt"),
            "crypt section:\n{exported}"
        );
        assert!(
            exported.contains("[vault-path]"),
            "start-folder alias:\n{exported}"
        );
        assert!(
            exported.contains("remote = vault-path:\n"),
            "crypt must wrap the alias at its root, not at vault-path:/enc, which is \
             vault:/enc/enc:\n{exported}"
        );
        let crypt_header = exported
            .lines()
            .find(|line| line.starts_with('[') && line.contains("crypt"))
            .unwrap_or("");
        assert_ne!(
            crypt_header, "[vault]",
            "crypt must not take the clear name"
        );
        // L8 of the 4.2.1 closeout: the note is a warning, with the real
        // names, that the name the operator knew as the crypt is the clear
        // remote in this file.
        let crypt_name = crypt_header.trim_matches(['[', ']']);
        assert!(
            exported.contains("`vault:` in this file is NOT encrypted"),
            "the note must warn that the clear name is not encrypted:\n{exported}"
        );
        assert!(
            exported.contains(&format!("use `{crypt_name}:`")),
            "the note must name the crypt section to use instead:\n{exported}"
        );

        // The round trip: importing this export gives back the crypt profile
        // on the same server, starting in the same folder, with the same key.
        let reimport = std::env::temp_dir().join(format!(
            "aeroftp-test-reimport-crypt-subfolder-{}.conf",
            std::process::id()
        ));
        std::fs::write(&reimport, &exported).expect("write");
        let again = import_rclone(&reimport).expect("re-import");
        std::fs::remove_file(&reimport).ok();
        let crypt = again
            .servers
            .iter()
            .find(|s| {
                s.options
                    .as_ref()
                    .and_then(|o| o.get("rcloneCryptEnabled"))
                    .and_then(|v| v.as_bool())
                    == Some(true)
            })
            .unwrap_or_else(|| {
                panic!(
                    "the crypt remote must come back as a crypt profile, skipped: {:?}\n{exported}",
                    again
                        .skipped
                        .iter()
                        .map(|s| format!("{}: {}", s.name, s.reason))
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(crypt.name, crypt_name);
        assert_eq!(crypt.host, "sftp.example.com");
        assert_eq!(crypt.username, "demo");
        assert_eq!(
            crypt.initial_path.as_deref(),
            Some("/enc"),
            "the crypt must open in the folder it was exported from:\n{exported}"
        );
        assert_eq!(
            crypt
                .options
                .as_ref()
                .and_then(|o| o.get("rcloneCryptPassword"))
                .and_then(|v| v.as_str()),
            Some("topsecret")
        );
    }

    /// The imported crypt path is from the clear remote's root, the alias
    /// base already points into it: the path is taken relative to the
    /// alias's folder, and one outside it wraps the clear remote.
    #[test]
    fn crypt_export_remote_target_is_relative_to_the_alias_folder() {
        let imported = |target: &str| serde_json::json!({ "rcloneCryptRemote": target });
        let at = |target: &str| {
            crypt_export_remote_target(
                "nas-path",
                "nas",
                Some(AliasRoot::Folder("/team")),
                None,
                &imported(target),
            )
        };
        assert_eq!(at("x:/team"), "nas-path:");
        assert_eq!(at("x:team/vault"), "nas-path:/vault");
        assert_eq!(at("x:/other"), "nas:/other");
        assert_eq!(
            at("x:/teamwork"),
            "nas:/teamwork",
            "a prefix is not a folder"
        );
        assert_eq!(
            crypt_export_remote_target("nas", "nas", None, None, &imported("x:/enc")),
            "nas:/enc"
        );
        assert_eq!(
            crypt_export_remote_target(
                "nas-path",
                "nas",
                Some(AliasRoot::Folder("/team")),
                None,
                &serde_json::json!({ "rcloneCryptOverlayScope": "/vault" })
            ),
            "nas-path:/vault",
            "the overlay scope is already relative to the start folder"
        );
        // No alias points at the folder: the crypt wraps the clear remote
        // there, as the alias would have held it. An imported path is from
        // the clear remote's root and does not need it.
        let scoped = |scope: &str| serde_json::json!({ "rcloneCryptOverlayScope": scope });
        let unaliased = |folder: &str, options: &serde_json::Value| {
            crypt_export_remote_target("nas", "nas", None, Some(folder), options)
        };
        assert_eq!(unaliased("/data ", &scoped("/vault")), "nas:/data /vault");
        assert_eq!(unaliased("data/", &scoped("vault/")), "nas:data/vault");
        assert_eq!(unaliased("/data ", &scoped("")), "nas:/data ");
        assert_eq!(unaliased("/data ", &imported("x:/enc")), "nas:/enc");
    }

    /// A crypt over an alias imports onto what the alias points at; a chain
    /// is followed, and one that loops is refused instead of spinning.
    #[test]
    fn a_crypt_over_an_alias_resolves_to_the_aliased_remote() {
        let section = |pairs: &[(&str, &str)]| -> RcloneRemote {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let sections: HashMap<String, RcloneRemote> = HashMap::from([
            ("nas".to_string(), section(&[("type", "sftp")])),
            (
                "nas-path".to_string(),
                section(&[("type", "alias"), ("remote", "nas:/team")]),
            ),
            (
                "deeper".to_string(),
                section(&[("type", "alias"), ("remote", "nas-path:docs")]),
            ),
            (
                "loop".to_string(),
                section(&[("type", "alias"), ("remote", "loop:x")]),
            ),
        ]);
        assert_eq!(
            resolve_alias_target("nas-path:", &sections).unwrap(),
            "nas:/team"
        );
        assert_eq!(
            resolve_alias_target("nas-path:/vault", &sections).unwrap(),
            "nas:/team/vault"
        );
        assert_eq!(
            resolve_alias_target("deeper:v", &sections).unwrap(),
            "nas:/team/docs/v"
        );
        assert_eq!(
            resolve_alias_target("nas:/enc", &sections).unwrap(),
            "nas:/enc"
        );
        assert!(resolve_alias_target("loop:", &sections).is_err());
    }

    #[test]
    fn test_export_rclone_crypt_scope_and_missing_password() {
        let servers = vec![RcloneExportServer {
            id: "drive".to_string(),
            name: "drive".to_string(),
            host: "www.googleapis.com".to_string(),
            port: 443,
            username: "me".to_string(),
            protocol: Some("googledrive".to_string()),
            options: Some(serde_json::json!({
                "rcloneCryptEnabled": true,
                "rcloneCryptOverlayScope": "/vault",
            })),
            provider_id: Some("googledrive".to_string()),
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-export-crypt-scope.conf");
        export_rclone(&servers, &HashMap::new(), &tmp).expect("export");
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(
            conf.contains("[drive-crypt]"),
            "default crypt name:\n{conf}"
        );
        assert!(
            conf.contains("remote = drive:/vault"),
            "scope becomes remote path:\n{conf}"
        );
        assert!(
            conf.contains("# password required but unavailable"),
            "missing password must not emit a broken line:\n{conf}"
        );
        let has_pw_line = conf
            .lines()
            .any(|l| l.trim_start().starts_with("password ="));
        assert!(!has_pw_line, "must not emit password =:\n{conf}");
    }

    #[test]
    fn test_export_rclone_s3_crypt_wraps_bucket_alias() {
        let servers = vec![RcloneExportServer {
            id: "minio".to_string(),
            name: "minio".to_string(),
            host: "s3.lab.example.test".to_string(),
            port: 443,
            username: "AKIAEXAMPLE".to_string(),
            protocol: Some("s3".to_string()),
            options: Some(serde_json::json!({
                "region": "us-east-1",
                "endpoint": "https://s3.lab.example.test",
                "bucket": "aeroftp-test",
                "rcloneCryptEnabled": true,
                "rcloneCryptOverlayScope": "/vault",
                "rcloneCryptPassword": "topsecret",
            })),
            provider_id: Some("minio".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("minio".to_string(), "s3secret".to_string());
        let tmp = std::env::temp_dir().join("aeroftp-test-export-s3-crypt-alias.conf");
        let n = export_rclone(&servers, &passwords, &tmp)
            .expect("export")
            .exported;
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(n >= 2, "s3 + alias + crypt: {n}\n{conf}");
        assert!(
            conf.contains("[minio-aeroftp-test]"),
            "bucket alias:\n{conf}"
        );
        assert!(
            conf.contains("remote = minio-aeroftp-test:/vault"),
            "crypt must wrap the bucket alias, not minio:/vault:\n{conf}"
        );
        assert!(
            !conf.contains("remote = minio:/vault"),
            "must not point crypt at a bucket named vault:\n{conf}"
        );
    }

    /// #128-D: pCloud's rclone `hostname` must be a real API host, not the
    /// display label AeroFTP stores in `host`. US omits it (rclone default
    /// api.pcloud.com); EU emits eapi.pcloud.com. Region may arrive via the
    /// host label or `options.region`.
    #[test]
    fn test_export_rclone_pcloud_region_hostname() {
        // US profile: host is a display label, no options.region -> no hostname.
        let us = vec![RcloneExportServer {
            id: "pcloud-us".to_string(),
            name: "pcloud-us".to_string(),
            host: "pCloud (US)".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("pcloud".to_string()),
            options: None,
            provider_id: Some("pcloud".to_string()),
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-pcloud-us.conf");
        export_rclone(&us, &HashMap::new(), &tmp).expect("export");
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(conf.contains("type = pcloud"), "type:\n{conf}");
        assert!(
            !conf.contains("hostname ="),
            "US must omit hostname (rclone defaults to api.pcloud.com):\n{conf}"
        );
        assert!(
            !conf.contains("pCloud (US)"),
            "the display label must never be emitted as a hostname:\n{conf}"
        );

        // EU via the host label.
        let eu = vec![RcloneExportServer {
            id: "pcloud-eu".to_string(),
            name: "pcloud-eu".to_string(),
            host: "pCloud (EU)".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("pcloud".to_string()),
            options: None,
            provider_id: Some("pcloud".to_string()),
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-pcloud-eu.conf");
        export_rclone(&eu, &HashMap::new(), &tmp).expect("export");
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(
            conf.contains("hostname = eapi.pcloud.com"),
            "EU must emit eapi.pcloud.com:\n{conf}"
        );

        // EU via options.region, and the import maps the hostname back to region.
        let eu2 = vec![RcloneExportServer {
            id: "pcloud-eu2".to_string(),
            name: "pcloud-eu2".to_string(),
            host: "anything".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("pcloud".to_string()),
            options: Some(serde_json::json!({ "region": "EU" })),
            provider_id: Some("pcloud".to_string()),
        }];
        let tmp = std::env::temp_dir().join("aeroftp-test-pcloud-eu2.conf");
        export_rclone(&eu2, &HashMap::new(), &tmp).expect("export");
        let conf = std::fs::read_to_string(&tmp).expect("read");
        std::fs::remove_file(&tmp).ok();
        assert!(conf.contains("hostname = eapi.pcloud.com"), "EU2:\n{conf}");
        let result = import_rclone(&tmp_write(&conf, "aeroftp-reimport-pcloud-eu.conf")).unwrap();
        let p = result
            .servers
            .iter()
            .find(|s| s.protocol.as_deref() == Some("pcloud"))
            .expect("pcloud server");
        assert_eq!(p.host, "eapi.pcloud.com", "host maps to EU API");
        assert_eq!(
            p.options
                .as_ref()
                .and_then(|o| o.get("region"))
                .and_then(|v| v.as_str()),
            Some("eu"),
            "imported region must be EU"
        );
    }

    /// Without injected secrets the OAuth arm must emit a `reconnect` guidance
    /// comment, never a half-formed `token =` line: no silently broken remote.
    #[test]
    fn test_export_rclone_oauth_without_secrets_emits_reconnect_comment() {
        let servers = vec![RcloneExportServer {
            id: "drive-noauth".to_string(),
            name: "drive-noauth".to_string(),
            host: "www.googleapis.com".to_string(),
            port: 443,
            username: "me@example.com".to_string(),
            protocol: Some("googledrive".to_string()),
            options: None,
            provider_id: Some("googledrive".to_string()),
        }];
        let passwords = HashMap::new();
        let tmp = std::env::temp_dir().join("aeroftp-test-oauth-noauth.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(conf.contains("type = drive"), "type present:\n{conf}");
        assert!(
            !conf.contains("token = "),
            "must not emit a token line without credentials:\n{conf}"
        );
        assert!(
            conf.contains("rclone config reconnect"),
            "must emit reconnect guidance:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_webdav_nextcloud_appends_dav_path() {
        // Bug (2026-06-03): exporting a Nextcloud profile with a bare host
        // wrote `url = https://host` without the `/remote.php/dav/files/<user>/`
        // collection root rclone's nextcloud vendor requires, so the exported
        // remote could not list or transfer.
        let servers = vec![RcloneExportServer {
            id: "ncloud".to_string(),
            name: "ncloud".to_string(),
            host: "https://cloud.lab.example.test".to_string(),
            port: 443,
            username: "alice".to_string(),
            protocol: Some("webdav".to_string()),
            options: None,
            provider_id: Some("nextcloud".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("ncloud".to_string(), "ncsecret".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-webdav-nc.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("vendor = nextcloud"),
            "expected nextcloud vendor:\n{conf}"
        );
        assert!(
            conf.contains("url = https://cloud.lab.example.test/remote.php/dav/files/alice/"),
            "must synthesise the DAV collection root:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_murena_preset_uses_the_nextcloud_vendor() {
        // Murena Workspace is Nextcloud: the preset stores the collection URL
        // with `{username}`, which the export fills in (the host carries the
        // path, so it is written as stored, trailing slash included), under
        // the vendor that gives rclone Nextcloud's chunked upload and
        // checksums.
        let servers = vec![RcloneExportServer {
            id: "murena".to_string(),
            name: "murena".to_string(),
            host: "https://murena.io/remote.php/dav/files/{username}/".to_string(),
            port: 443,
            username: "alice".to_string(),
            protocol: Some("webdav".to_string()),
            options: None,
            provider_id: Some("murena".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("murena".to_string(), "app-password".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-webdav-murena.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(conf.contains("vendor = nextcloud"), "{conf}");
        assert!(
            conf.contains("url = https://murena.io/remote.php/dav/files/alice/\n"),
            "{conf}"
        );
    }

    /// A hosted Nextcloud preset survives export and import: rclone stores
    /// `vendor = nextcloud`, and the host names the preset back, so the
    /// reimported profile keys as the same drive as the original. A lookalike
    /// host stays generic Nextcloud.
    #[test]
    fn a_hosted_nextcloud_preset_round_trips_through_rclone() {
        use crate::storage_dedup::{dedup_key, ProfileView};
        let cases = [
            (
                "murena",
                "https://murena.io/remote.php/dav/files/{username}/",
                Some("murena"),
            ),
            (
                "murena",
                "https://MURENA.IO:443/remote.php/dav/files/{username}/",
                Some("murena"),
            ),
            (
                "felicloud",
                "https://cloud.felicloud.com/remote.php/dav/files/{username}/",
                Some("felicloud"),
            ),
            (
                "tabdigital",
                "https://fie.nl.tab.digital/remote.php/dav/files/{username}/",
                Some("tabdigital"),
            ),
            (
                "nextcloud",
                "https://murena.io.evil.example/remote.php/dav/files/{username}/",
                None,
            ),
            (
                "nextcloud",
                "https://notmurena.io/remote.php/dav/files/{username}/",
                None,
            ),
        ];
        for (i, (id, host, expected)) in cases.into_iter().enumerate() {
            let name = format!("nc{i}");
            let servers = vec![RcloneExportServer {
                id: name.clone(),
                name: name.clone(),
                host: host.to_string(),
                port: 443,
                username: "alice".to_string(),
                protocol: Some("webdav".to_string()),
                options: None,
                provider_id: Some(id.to_string()),
            }];
            let mut passwords = HashMap::new();
            passwords.insert(name.clone(), "app-password".to_string());
            let path = std::env::temp_dir().join(format!(
                "aeroftp-test-nc-round-trip-{}-{i}.conf",
                std::process::id()
            ));
            export_rclone(&servers, &passwords, &path).expect("export");
            let conf = std::fs::read_to_string(&path).expect("read conf");
            assert!(conf.contains("vendor = nextcloud"), "{conf}");
            let result = import_rclone(&path).expect("import");
            std::fs::remove_file(&path).ok();
            let back = result
                .servers
                .iter()
                .find(|s| s.name == name)
                .expect("imported");
            assert_eq!(
                back.provider_id.as_deref(),
                Some(expected.unwrap_or("nextcloud")),
                "{host}"
            );
            assert_eq!(back.username, "alice", "{host}");
            if let Some(preset) = expected {
                let key = |provider_id: &str, host: &str| {
                    dedup_key(&ProfileView {
                        id: "p",
                        protocol: "webdav",
                        provider_id: Some(provider_id),
                        host,
                        port: 443,
                        username: "alice",
                        used: None,
                        total: None,
                        options: None,
                    })
                };
                assert_eq!(
                    key(preset, host),
                    key(preset, &back.host),
                    "{host}: one drive"
                );
            }
        }
    }

    /// A WebDAV remote whose URL has a backslash in its host is refused:
    /// rclone refuses it too, and reading it at `/` would name the server
    /// after the backslash (`murena.io`) instead of the one a URL parser
    /// reaches (`evil.example`). A backslash in the path is kept.
    #[test]
    fn a_webdav_url_with_a_backslash_in_its_host_is_refused() {
        let remote = |url: &str| {
            RcloneRemote::from([
                ("type".to_string(), "webdav".to_string()),
                ("url".to_string(), url.to_string()),
                ("vendor".to_string(), "nextcloud".to_string()),
                ("user".to_string(), "alice".to_string()),
            ])
        };
        for url in [
            "https://evil.example\\@murena.io/remote.php/dav/files/alice/",
            "https://murena.io\\remote.php\\dav",
        ] {
            assert!(
                map_remote("r", &remote(url), None, ImportSourceKind::Template).is_err(),
                "{url}"
            );
        }
        let kept = map_remote(
            "r",
            &remote("https://murena.io/remote.php/dav/files/alice/a\\b/"),
            None,
            ImportSourceKind::Template,
        )
        .unwrap();
        assert_eq!(kept.provider_id.as_deref(), Some("murena"));
        assert_eq!(kept.host, "murena.io");
    }

    /// A generic Nextcloud profile saved on murena.io before the Murena
    /// preset existed and the same account imported from rclone now (which
    /// names it `murena`) are one drive: the storage summary counts one
    /// account and its quota once.
    #[test]
    fn an_existing_nextcloud_profile_and_its_murena_import_count_once() {
        use crate::storage_dedup::{aggregate, ProfileView};
        let imported = map_remote(
            "murena",
            &RcloneRemote::from([
                ("type".to_string(), "webdav".to_string()),
                (
                    "url".to_string(),
                    "https://murena.io/remote.php/dav/files/alice/".to_string(),
                ),
                ("vendor".to_string(), "nextcloud".to_string()),
                ("user".to_string(), "alice".to_string()),
            ]),
            None,
            ImportSourceKind::Template,
        )
        .unwrap();
        assert_eq!(imported.provider_id.as_deref(), Some("murena"));
        for legacy_host in [
            "https://murena.io",
            "https://murena.io/remote.php/dav/files/alice/",
            "murena.io:443",
        ] {
            let profiles = [
                ProfileView {
                    id: "existing",
                    protocol: "webdav",
                    provider_id: Some("nextcloud"),
                    host: legacy_host,
                    port: 443,
                    username: "alice",
                    used: Some(3_000_000_000),
                    total: Some(1_000_000_000_000),
                    options: None,
                },
                ProfileView {
                    id: "imported",
                    protocol: "webdav",
                    provider_id: imported.provider_id.as_deref(),
                    host: &imported.host,
                    port: imported.port as u64,
                    username: &imported.username,
                    used: Some(3_000_000_000),
                    total: Some(1_000_000_000_000),
                    options: None,
                },
            ];
            let summary = aggregate(&profiles);
            assert_eq!(summary.profiles, 2, "{legacy_host}");
            assert_eq!(summary.unique_count, 1, "{legacy_host}: one drive");
            assert_eq!(summary.total_used, 3_000_000_000, "{legacy_host}");
            assert_eq!(summary.total_total, 1_000_000_000_000, "{legacy_host}");
            assert_eq!(summary.deduped_quota_count, 1, "{legacy_host}");
        }
    }

    /// An rclone remote pointing below the account root of a hosted Nextcloud
    /// preset keeps its subcollection: the preset's server template fills only
    /// an empty host (`apply_webdav_profile_defaults`), and the imported path
    /// stays in `basePath`, so the connect URL ends with the subcollection,
    /// not the account root.
    #[test]
    fn an_imported_hosted_nextcloud_subcollection_keeps_its_path() {
        let imported = map_remote(
            "murena-team",
            &RcloneRemote::from([
                ("type".to_string(), "webdav".to_string()),
                (
                    "url".to_string(),
                    "https://murena.io/remote.php/dav/files/alice/Team/".to_string(),
                ),
                ("vendor".to_string(), "nextcloud".to_string()),
                ("user".to_string(), "alice".to_string()),
            ]),
            None,
            ImportSourceKind::Template,
        )
        .unwrap();
        assert_eq!(imported.provider_id.as_deref(), Some("murena"));
        assert_eq!(imported.host, "murena.io");
        assert_eq!(
            imported.options.as_ref().unwrap()["basePath"],
            "/remote.php/dav/files/alice/Team/",
            "the subcollection stays in basePath"
        );
        // Run the complete imported profile through normal connection
        // preparation: the preset's server template fills only an empty host,
        // and the profile's own options apply after the preset defaults, so
        // the imported collection survives to the connect URL.
        let profile = serde_json::json!({
            "protocol": "webdav",
            "providerId": "murena",
            "host": imported.host,
            "port": imported.port,
            "username": "alice",
            "initialPath": imported.initial_path,
            "options": imported.options,
        });
        let (extra, resolved_host) = crate::profile_loader::profile_connection_extra(
            &profile,
            crate::providers::ProviderType::WebDav,
            &imported.host,
        );
        assert_eq!(resolved_host, "murena.io");
        assert_eq!(
            extra.get("base_path").map(String::as_str),
            Some("/remote.php/dav/files/alice/Team/")
        );
        let config = crate::providers::ProviderConfig {
            name: "murena-team".into(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: resolved_host,
            port: Some(imported.port as u16),
            username: Some("alice".to_string()),
            password: None,
            initial_path: None,
            extra,
        };
        let connect = crate::providers::types::WebDavConfig::from_provider_config(&config).unwrap();
        assert_eq!(
            connect.url, "https://murena.io/remote.php/dav/files/alice/Team/",
            "the preset server template must not replace the imported collection"
        );
    }

    #[test]
    fn test_export_rclone_webdav_owncloud_appends_dav_path() {
        let servers = vec![RcloneExportServer {
            id: "ocloud".to_string(),
            name: "ocloud".to_string(),
            host: "https://oc.example.com".to_string(),
            port: 443,
            username: "bob".to_string(),
            protocol: Some("webdav".to_string()),
            options: None,
            provider_id: Some("owncloud".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("ocloud".to_string(), "ocsecret".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-webdav-oc.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("vendor = owncloud"),
            "expected owncloud vendor:\n{conf}"
        );
        assert!(
            conf.contains("url = https://oc.example.com/remote.php/dav/files/bob/"),
            "must synthesise the DAV collection root:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_webdav_nextcloud_existing_dav_path_not_duplicated() {
        // A profile that already carries a `/remote.php/...` path (basePath or
        // explicit URL) must be honoured verbatim, never double-appended.
        let servers = vec![RcloneExportServer {
            id: "ncloud".to_string(),
            name: "ncloud".to_string(),
            host: "https://cloud.lab.example.test".to_string(),
            port: 443,
            username: "alice".to_string(),
            protocol: Some("webdav".to_string()),
            options: Some(serde_json::json!({
                "basePath": "/remote.php/dav/files/alice/"
            })),
            provider_id: Some("nextcloud".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("ncloud".to_string(), "ncsecret".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-webdav-nc-dup.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("url = https://cloud.lab.example.test/remote.php/dav/files/alice/"),
            "existing DAV path must be kept as-is:\n{conf}"
        );
        assert!(
            !conf.contains("dav/files/alice/remote.php"),
            "must not double-append the DAV path:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_webdav_generic_vendor_untouched() {
        // Generic WebDAV (vendor `other`: Koofr, SharePoint, Fastmail) has no
        // Nextcloud collection convention and must be left exactly as-is.
        let servers = vec![RcloneExportServer {
            id: "generic".to_string(),
            name: "generic".to_string(),
            host: "https://dav.example.com".to_string(),
            port: 443,
            username: "carol".to_string(),
            protocol: Some("webdav".to_string()),
            options: None,
            provider_id: Some("webdav".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("generic".to_string(), "gsecret".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-webdav-generic.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("vendor = other"),
            "expected generic vendor=other:\n{conf}"
        );
        assert!(
            conf.contains("url = https://dav.example.com\n"),
            "generic WebDAV url must be untouched:\n{conf}"
        );
        assert!(
            !conf.contains("/remote.php/"),
            "must not inject a Nextcloud DAV path on generic WebDAV:\n{conf}"
        );
    }

    fn assert_s3_marker_advice(config: &str, names: &[&str]) {
        let flag = "--s3-directory-markers=false";
        let sections = parse_rclone_conf(config);
        for &name in names {
            let (notes, body) = notes_and_body(config, name);
            assert!(body.contains(&"directory_markers = true"));
            assert_eq!(sections[name]["directory_markers"], "true");
            let note = notes.join("\n");
            assert!(note.contains("Keep directory_markers enabled"));
            assert!(note.contains("can add a request per uploaded file"));
            assert!(
                note.contains("use --s3-directory-markers=false on that rclone copy command only")
            );
        }
        // Each flag is accounted for by a comment immediately above an S3 section.
        assert_eq!(config.matches(flag).count(), names.len());
        assert!(!config.contains("temporary copy"));
        assert!(!config.contains("directory_markers = false"));
    }

    #[test]
    fn test_export_directory_marker_advice_is_scoped_to_s3() {
        let servers = [
            export_server("first", "s3", None),
            export_server("plain", "ftp", None),
            export_server("second", "s3", None),
        ];
        let (_, config) = export_to_string(&servers, "mixed-markers");
        assert_s3_marker_advice(&config, &["first", "second"]);
        let sections = parse_rclone_conf(&config);
        assert_eq!(sections["plain"]["type"], "ftp");
        assert!(!sections["plain"].contains_key("directory_markers"));
        let (notes, body) = notes_and_body(&config, "plain");
        assert!(!notes
            .iter()
            .chain(&body)
            .any(|line| line.contains("directory_markers")));
    }

    #[test]
    fn test_export_backblaze_s3_uses_supported_rclone_provider() {
        let dir = tempfile::tempdir().unwrap();
        for provider_id in ["backblaze", "backblaze-b2"] {
            let servers = vec![RcloneExportServer {
                id: "b2-s3".into(),
                name: "b2-s3".into(),
                host: "s3.eu-central-003.backblazeb2.com".into(),
                port: 443,
                username: "test-key".into(),
                protocol: Some("s3".into()),
                options: Some(serde_json::json!({"bucket": "test-bucket"})),
                provider_id: Some(provider_id.into()),
            }];
            let path = dir.path().join("rclone.conf");
            export_rclone(&servers, &HashMap::new(), &path).unwrap();
            let config = std::fs::read_to_string(path).unwrap();
            assert!(config.contains("provider = Other\n"));
            assert!(!config.contains("provider = Backblaze"));
            assert_s3_marker_advice(&config, &["b2-s3"]);
            assert!(config.contains("s3.eu-central-003.backblazeb2.com"));
        }
    }

    #[test]
    fn profile_port_round_trip_s3() {
        for (host, port, options, expected, effective) in [
            (
                "https://s.example",
                7337,
                serde_json::json!({}),
                "https://s.example:7337",
                7337,
            ),
            (
                "s.example:7337",
                9000,
                serde_json::json!({}),
                "https://s.example:7337",
                7337,
            ),
            (
                "s.example",
                443,
                serde_json::json!({}),
                "https://s.example",
                443,
            ),
            (
                "http://localhost",
                80,
                serde_json::json!({}),
                "http://localhost",
                80,
            ),
            (
                "127.0.0.1",
                9000,
                serde_json::json!({}),
                "http://127.0.0.1:9000",
                9000,
            ),
            (
                "s.example",
                8443,
                serde_json::json!({"endpoint":"https://other.example/base"}),
                "https://other.example:8443/base",
                8443,
            ),
            (
                "https://s.example:443",
                7337,
                serde_json::json!({}),
                "https://s.example:443",
                443,
            ),
            (
                "[::1]",
                3900,
                serde_json::json!({}),
                "http://[::1]:3900",
                3900,
            ),
        ] {
            let mut profile = server_with("store", "s3", host, port, Some("custom-s3"), options);
            for _ in 0..2 {
                let (_, conf) = export_to_string(std::slice::from_ref(&profile), "port-s3");
                assert_eq!(
                    section_of(&conf, "store")
                        .lines()
                        .find_map(|line| line.strip_prefix("endpoint = ")),
                    Some(expected)
                );
                let back = import_section(&conf, "store");
                assert_eq!(back.port, effective);
                assert_eq!(
                    back.host,
                    url::Url::parse(expected).unwrap().host_str().unwrap()
                );
                profile.host = back.host;
                profile.port = back.port;
                profile.options = back.options;
                profile.provider_id = back.provider_id;
            }
        }
    }

    #[test]
    fn profile_port_preset_endpoints() {
        for (preset, expected) in [
            ("coritan", "https://s3.fra.coritan.com:7337"),
            ("quotaless-s3", "https://io.quotaless.cloud:8000"),
            ("filen-desktop-s3", "https://local.s3.filen.io:1800"),
        ] {
            let profile = server_with(
                "store",
                "s3",
                "",
                443,
                Some(preset),
                serde_json::json!({"region":"fra"}),
            );
            let (_, conf) = export_to_string(&[profile], "preset-port");
            assert!(
                section_of(&conf, "store")
                    .lines()
                    .any(|line| line.strip_prefix("endpoint = ") == Some(expected)),
                "{preset}"
            );
        }
    }

    #[test]
    fn profile_port_round_trip_swift() {
        for (host, port) in [
            ("http://id.example/v3", 443),
            ("https://id.example/v3", 8443),
            ("id.example/v3", 8443),
            ("https://id.example:8443/v3", 443),
        ] {
            // The `http://` one is exported only with its consent.
            let accepted = serde_json::json!({"allowCleartextAuth": true});
            let profile = server_with("identity", "swift", host, port, None, accepted);
            let config = crate::providers::ProviderConfig {
                name: profile.name.clone(),
                provider_type: crate::providers::ProviderType::Swift,
                host: profile.host.clone(),
                port: Some(port as u16),
                username: None,
                password: None,
                initial_path: None,
                extra: HashMap::new(),
            };
            let native = crate::providers::swift::SwiftConfig::from_provider_config(&config)
                .unwrap()
                .auth_url;
            let (_, conf) = export_to_string(&[profile], "port-swift");
            assert!(section_of(&conf, "identity")
                .lines()
                .any(|line| line.strip_prefix("auth = ") == Some(&native)));
            assert_eq!(
                import_section(&conf, "identity").port,
                u32::from(
                    url::Url::parse(&native)
                        .unwrap()
                        .port_or_known_default()
                        .unwrap()
                )
            );
        }
    }

    #[test]
    fn s3_export_requires_cleartext_consent() {
        for (host, port) in [
            ("store.example", 9000),
            ("store.example:3900", 443),
            ("http://store.example", 80),
            ("127.example", 9001),
        ] {
            for options in [
                serde_json::json!({}),
                serde_json::json!({"allowCleartextEndpoint":false}),
                serde_json::json!({"allow_cleartext_endpoint":"yes"}),
                serde_json::json!({"allowCleartextEndpoint":"tr\nue"}),
            ] {
                let profile = server_with("store", "s3", host, port, Some("custom-s3"), options);
                let (outcome, conf) = export_to_string(&[profile], "no-consent");
                assert_eq!(outcome.profiles, 0);
                assert!(conf.is_empty());
                assert!(outcome.skipped[0].reason.contains("cleartext"));
            }
        }
        for options in [
            serde_json::json!({"allowCleartextEndpoint":true}),
            serde_json::json!({"allow_cleartext_endpoint":" TRUE "}),
        ] {
            let profile = server_with(
                "store",
                "s3",
                "store.example",
                9000,
                Some("custom-s3"),
                options,
            );
            let (_, conf) = export_to_string(&[profile], "consented");
            assert!(section_of(&conf, "store").contains("endpoint = http://store.example:9000\n"));
        }
    }

    /// rclone has no such question, so a profile nobody accepted is left out
    /// with the reason, like an S3 one.
    #[test]
    fn swift_export_requires_cleartext_consent() {
        let export = |host: &str, options: serde_json::Value| {
            export_to_string(
                &[server_with("identity", "swift", host, 443, None, options)],
                "swift-consent",
            )
        };
        for options in [
            serde_json::json!({}),
            serde_json::json!({"allowCleartextStorage": true}),
            serde_json::json!({"allowCleartextAuth": false}),
        ] {
            let (outcome, conf) = export("http://id.example:5000/v3", options);
            assert_eq!(outcome.profiles, 0);
            assert!(conf.is_empty(), "{conf}");
            assert!(outcome.skipped[0].reason.contains("cleartext"));
        }
        for (host, options) in [
            (
                "http://id.example:5000/v3",
                serde_json::json!({"allow_cleartext_auth": "true"}),
            ),
            ("http://127.0.0.1:5000/v3", serde_json::json!({})),
            ("https://id.example/v3", serde_json::json!({})),
        ] {
            let (_, conf) = export(host, options);
            assert!(section_of(&conf, "identity").contains(&format!("auth = {host}\n")));
        }
    }

    #[test]
    fn profile_port_import_s3() {
        for (endpoint, port) in [
            ("http://store.example", 80),
            ("store.example:3900", 3900),
            ("https://store.example:7337", 7337),
        ] {
            let conf = format!("[store]\ntype = s3\nprovider = Other\nendpoint = {endpoint}\n");
            let profile = import_section(&conf, "store");
            assert_eq!(profile.port, port);
            assert_eq!(profile.host, "store.example");
        }
    }

    #[test]
    fn profile_port_round_trip_webdav() {
        for (host, port) in [
            ("http://dav.example/team", 443),
            ("https://dav.example/team", 8443),
            ("https://dav.example:8443/team", 443),
            ("dav.example:8443/team", 443),
            ("dav.example/team", 8443),
            ("dav.example:80/team", 443),
        ] {
            let profile = server_with("dav", "webdav", host, port, None, serde_json::json!({}));
            let native =
                webdav_connect_url("custom-webdav", host, port, &profile.username).unwrap();
            let (_, conf) = export_to_string(&[profile], "port-dav");
            assert!(
                section_of(&conf, "dav")
                    .lines()
                    .any(|line| line.strip_prefix("url = ") == Some(&native)),
                "{host}"
            );
            assert_eq!(
                import_section(&conf, "dav").port,
                u32::from(
                    url::Url::parse(&native)
                        .unwrap()
                        .port_or_known_default()
                        .unwrap()
                )
            );
        }
    }

    /// rclone's `Minio` provider defaults to path-style, as `Other` does: a
    /// MinIO profile stored as virtual-host keeps that choice through export
    /// and import (Requested 176), and one stored as path-style needs no line.
    #[test]
    fn a_minio_profile_keeps_its_addressing_through_export_and_import() {
        for (stored, line) in [
            (serde_json::json!(false), Some("force_path_style = false\n")),
            (
                serde_json::json!("False"),
                Some("force_path_style = false\n"),
            ),
            (serde_json::json!(true), None),
        ] {
            let servers = vec![RcloneExportServer {
                id: "minio".into(),
                name: "minio".into(),
                host: "minio.example.test".into(),
                port: 9000,
                username: "AK".into(),
                protocol: Some("s3".into()),
                options: Some(serde_json::json!({
                    "endpoint": "https://minio.example.test:9000",
                    "pathStyle": stored,
                })),
                provider_id: Some("minio".into()),
            }];
            let (_, conf) = export_to_string(&servers, "minio-addressing");
            let section = section_of(&conf, "minio");
            assert!(section.contains("provider = Minio\n"), "{conf}");
            match line {
                Some(line) => assert!(section.contains(line), "{stored}: {conf}"),
                None => assert!(!section.contains("force_path_style"), "{stored}: {conf}"),
            }
            let back = import_section(&conf, "minio");
            let want = stored.as_bool().unwrap_or(false);
            assert_eq!(
                back.options
                    .as_ref()
                    .and_then(|o| o.get("pathStyle"))
                    .and_then(|v| v.as_bool()),
                Some(want),
                "{stored}: {conf}"
            );
        }
    }

    #[test]
    fn test_export_tigris_s3_is_other_with_explicit_region_and_addressing() {
        let export = |options: serde_json::Value, host: &str| {
            let servers = vec![RcloneExportServer {
                id: "tigris".into(),
                name: "tigris".into(),
                host: host.into(),
                port: 443,
                username: "tid_test".into(),
                protocol: Some("s3".into()),
                options: Some(options),
                provider_id: Some("tigris".into()),
            }];
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rclone.conf");
            export_rclone(&servers, &HashMap::new(), &path).unwrap();
            std::fs::read_to_string(path).unwrap()
        };

        // Preset defaults only: the endpoint comes from the manifest, region
        // and addressing are written explicitly.
        let conf = export(serde_json::json!({ "bucket": "photos" }), "");
        assert!(conf.contains("provider = Other\n"), "{conf}");
        assert!(
            conf.contains("endpoint = https://t3.storage.dev\n"),
            "{conf}"
        );
        assert!(conf.contains("region = auto\n"), "{conf}");
        assert!(conf.contains("force_path_style = false\n"), "{conf}");
        assert_eq!(conf.matches("region = ").count(), 1, "{conf}");

        // A stored region is not duplicated and a stored addressing choice wins.
        let conf = export(
            serde_json::json!({ "bucket": "photos", "region": "auto", "pathStyle": true }),
            "fly.storage.tigris.dev",
        );
        assert_eq!(conf.matches("region = ").count(), 1, "{conf}");
        assert!(
            conf.contains("endpoint = https://fly.storage.tigris.dev\n"),
            "{conf}"
        );
        assert!(conf.contains("force_path_style = true\n"), "{conf}");

        // A pinned bucket with dots defaults to path-style; an explicit
        // choice still wins.
        let conf = export(serde_json::json!({ "bucket": "photos.example" }), "");
        assert!(conf.contains("force_path_style = true\n"), "{conf}");
        let conf = export(
            serde_json::json!({ "bucket": "photos.example", "pathStyle": false }),
            "",
        );
        assert!(conf.contains("force_path_style = false\n"), "{conf}");

        // A blank region is no region: `auto` is written once.
        for blank in ["", "   "] {
            let conf = export(
                serde_json::json!({ "bucket": "photos", "region": blank }),
                "",
            );
            assert!(conf.contains("region = auto\n"), "{conf}");
            assert_eq!(conf.matches("region = ").count(), 1, "{conf}");
        }

        // A string addressing choice counts like a bool, in either case.
        for (stored, expected) in [("true", true), ("TRUE", true), (" false ", false)] {
            let conf = export(
                serde_json::json!({ "bucket": "photos.example", "path_style": stored }),
                "",
            );
            assert!(
                conf.contains(&format!("force_path_style = {expected}\n")),
                "{stored}: {conf}"
            );
        }
        let conf = export(
            serde_json::json!({ "bucket": "photos", "pathStyle": "true" }),
            "",
        );
        assert!(conf.contains("force_path_style = true\n"), "{conf}");
    }

    #[test]
    fn test_export_rclone_s3_registry_endpoint_fallback() {
        // #3 regression: Google Cloud Storage S3-interop profiles store the
        // bucket but not the endpoint (it comes from the provider registry).
        // Before the fix the export emitted no endpoint and rclone fell back
        // to the unreachable AWS auto-region host. The export must now resolve
        // the preset endpoint just like the connect path.
        let servers = vec![RcloneExportServer {
            id: "gcs".to_string(),
            name: "gcs".to_string(),
            host: String::new(),
            port: 443,
            username: "GOOGTESTKEY".to_string(),
            protocol: Some("s3".to_string()),
            options: Some(serde_json::json!({ "bucket": "gcsbucket" })),
            provider_id: Some("google-cloud-storage".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("gcs".to_string(), "gcssecret".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-s3-gcs.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("endpoint = https://storage.googleapis.com"),
            "must resolve the GCS preset endpoint:\n{conf}"
        );
        assert!(
            !conf.contains("amazonaws.com"),
            "must not leave rclone to fall back to the AWS auto-region:\n{conf}"
        );
        // Loopback guard must not trip for a public endpoint.
        assert!(
            !conf.contains("no_check_certificate"),
            "public endpoint must keep cert verification:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_s3_loopback_no_check_certificate() {
        // #2 regression: the Filen Desktop S3 bridge runs on a self-signed
        // loopback endpoint without IP SANs. rclone rejects it unless
        // `no_check_certificate` is set, mirroring AeroFTP's accept-invalid-
        // certs-on-loopback behaviour.
        let servers = vec![RcloneExportServer {
            id: "filen-s3".to_string(),
            name: "filen-s3".to_string(),
            host: String::new(),
            port: 1800,
            username: "FILENKEY".to_string(),
            protocol: Some("s3".to_string()),
            options: Some(serde_json::json!({
                "endpoint": "https://127.0.0.1:1800",
                "bucket": "filen",
                "verifyCert": false
            })),
            provider_id: Some("filen-desktop-s3".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("filen-s3".to_string(), "filensecret".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-s3-filen.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("endpoint = https://127.0.0.1:1800"),
            "loopback endpoint must be preserved:\n{conf}"
        );
        assert!(
            conf.contains("no_check_certificate = true"),
            "loopback self-signed bridge must disable cert verification:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_s3_public_endpoint_keeps_cert_check() {
        // Regression guard: a normal public S3 endpoint must keep certificate
        // verification and must not be rewritten.
        let servers = vec![RcloneExportServer {
            id: "aws".to_string(),
            name: "aws".to_string(),
            host: "s3.amazonaws.com".to_string(),
            port: 443,
            username: "AKIAEXAMPLE".to_string(),
            protocol: Some("s3".to_string()),
            options: Some(serde_json::json!({ "region": "eu-west-1", "bucket": "mybucket" })),
            provider_id: Some("amazon-s3".to_string()),
        }];
        let mut passwords = HashMap::new();
        passwords.insert("aws".to_string(), "s3secret".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-s3-aws-public.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        assert!(
            conf.contains("endpoint = https://s3.amazonaws.com"),
            "host endpoint must be preserved:\n{conf}"
        );
        assert!(
            !conf.contains("no_check_certificate"),
            "public endpoint must keep cert verification:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_rejects_ini_section_injection() {
        // A profile whose host/username/options carry CR/LF must not be able to
        // forge a second [section] in the generated rclone.conf.
        let servers = vec![RcloneExportServer {
            id: "victim".to_string(),
            name: "victim".to_string(),
            host: "h\n[evil]\ntype = local".to_string(),
            port: 21,
            username: "u\r\n[evil2]\ntype = local".to_string(),
            protocol: Some("ftp".to_string()),
            options: Some(serde_json::json!({ "bucket": "b\n[evil3]\ntype = local" })),
            provider_id: None,
        }];
        let mut passwords = HashMap::new();
        passwords.insert("victim".to_string(), "p\n[evil4]\ntype = local".to_string());

        let tmp = std::env::temp_dir().join("aeroftp-test-export-ini-injection.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        // The injected text may survive as an inline substring of a value line
        // (e.g. `host = h[evil]type = local`), which is harmless; what must NOT
        // happen is a forged section header or backend line of its own. Check
        // line-anchored.
        for line in conf.lines() {
            let t = line.trim();
            assert!(
                !t.starts_with("[evil"),
                "forged section header must not be its own line: {line:?}\n{conf}"
            );
            assert_ne!(
                t, "type = local",
                "forged backend line must not appear: {line:?}\n{conf}"
            );
        }
        // Exactly one real section header for the single exported remote.
        let headers: Vec<&str> = conf
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with('[') && l.ends_with(']'))
            .collect();
        assert_eq!(
            headers,
            ["[victim]"],
            "exactly one real section header expected:\n{conf}"
        );
    }

    #[test]
    fn test_export_rclone_b2_key_rejects_ini_injection() {
        // F-05: the ftp test above only exercises obscure_password (base64,
        // newline-free). Backblaze b2 writes the application key verbatim and so
        // MUST run it through ini_value; a CR/LF key must not forge a second
        // [section]. This regresses F-01 (the b2 gap that skipped ini_value).
        let servers = vec![RcloneExportServer {
            id: "victim".to_string(),
            name: "victim".to_string(),
            host: String::new(),
            port: 443,
            username: "account-key-id".to_string(),
            protocol: Some("backblaze".to_string()),
            options: None,
            provider_id: None,
        }];
        let mut passwords = HashMap::new();
        passwords.insert(
            "victim".to_string(),
            "appkey\n[evil]\ntype = local".to_string(),
        );

        let tmp = std::env::temp_dir().join("aeroftp-test-export-ini-injection-b2.conf");
        export_rclone(&servers, &passwords, &tmp).expect("should export");
        let conf = std::fs::read_to_string(&tmp).expect("read conf");
        std::fs::remove_file(&tmp).ok();

        for line in conf.lines() {
            let t = line.trim();
            assert!(
                !t.starts_with("[evil"),
                "b2 forged section header on its own line: {line:?}\n{conf}"
            );
            assert_ne!(
                t, "type = local",
                "b2 forged backend line: {line:?}\n{conf}"
            );
        }
        let headers: Vec<&str> = conf
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with('[') && l.ends_with(']'))
            .collect();
        assert_eq!(
            headers,
            ["[victim]"],
            "exactly one real section header expected:\n{conf}"
        );
    }

    /// Two profiles of one name (a list saved before names were unique) were
    /// already two remotes, `Lab` and `Lab-2`, but both carried the second
    /// one's password: the map handed to the export was keyed by name.
    #[test]
    fn two_profiles_of_one_name_export_each_with_its_own_password() {
        let (servers, passwords) = crate::bridge_shared::two_profiles_named_lab::<RcloneExportServer>(
            serde_json::json!({"host": "a.example.com", "port": 22, "username": "u", "protocol": "sftp"}),
            serde_json::json!({"host": "b.example.com", "port": 22, "username": "u", "protocol": "sftp"}),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let outcome = export_rclone(&servers, &passwords, &path).unwrap();
        assert_eq!(outcome.exported, 2, "{:?}", outcome.skipped);
        let back = import_rclone(&path).unwrap();
        assert_eq!(
            crate::bridge_shared::names_hosts_secrets(&back.servers),
            crate::bridge_shared::owned3(&[
                ("Lab", "a.example.com", "secret-a"),
                ("Lab-2", "b.example.com", "secret-b"),
            ])
        );
    }

    // ---- 2026-11-06 live round trip: 118 profiles through rclone v1.75.2 ----

    /// The URL a WebDAV profile dials, the way the CLI and MCP connect builds
    /// it: the saved host, or the preset default an empty one takes, then the
    /// `{username}` template filled. `Err` is the refusal the connect gives.
    fn webdav_connect_url(
        provider_id: &str,
        host: &str,
        port: u32,
        user: &str,
    ) -> Result<String, String> {
        let profile = serde_json::json!({
            "protocol": "webdav", "providerId": provider_id, "host": host,
            "port": port, "username": user
        });
        let (extra, resolved_host) = crate::profile_loader::profile_connection_extra(
            &profile,
            crate::providers::ProviderType::WebDav,
            host,
        );
        let config = crate::providers::ProviderConfig {
            name: provider_id.to_string(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: resolved_host,
            port: Some(port as u16),
            username: Some(user.to_string()),
            password: Some("p".to_string()),
            initial_path: None,
            extra,
        };
        crate::providers::WebDavConfig::from_provider_config(&config)
            .map(|dav| dav.url)
            .map_err(|e| e.to_string())
    }

    /// The URL a Cyberduck bookmark addresses: Protocol, Hostname, Port, Path.
    fn duck_url(duck: &str) -> String {
        let value = |key: &str| {
            let marker = format!("<key>{key}</key>\n\t<string>");
            duck.find(&marker).map(|i| {
                let rest = &duck[i + marker.len()..];
                // The bookmark is XML: `&` is written `&amp;` and so on.
                rest[..rest.find("</string>").unwrap()]
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&apos;", "'")
                    .replace("&amp;", "&")
            })
        };
        let scheme = if value("Protocol").as_deref() == Some("davs") {
            "https"
        } else {
            "http"
        };
        let port = value("Port")
            .filter(|p| p != "443" && p != "80")
            .map(|p| format!(":{p}"));
        format!(
            "{scheme}://{}{}{}",
            value("Hostname").unwrap_or_default(),
            port.unwrap_or_default(),
            value("Path").unwrap_or_default()
        )
    }

    /// Every named WebDAV preset with a default server: a profile saved with
    /// an empty host dials that server, and the rclone and Cyberduck exports
    /// write the same address, for plain user names and for ones that need
    /// encoding in the path. A blank user name on a template preset is
    /// refused by all three instead of dialling `/dav//`.
    #[test]
    fn every_webdav_preset_default_resolves_alike_in_connect_and_both_exports() {
        let presets: Vec<_> = crate::connection_manifest::manifest()
            .presets
            .iter()
            .filter(|p| p.protocol == "webdav" && !p.generic)
            .filter_map(|p| {
                let server = p.defaults.get("server")?.as_str()?.to_string();
                let port = p
                    .defaults
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(443) as u32;
                Some((p.id.clone(), server, port))
            })
            .collect();
        assert!(presets.len() >= 10, "{presets:?}");
        for (id, server, port) in &presets {
            // Template presets run every user name of the shared case table the
            // URL form accepts, so the exports cannot drift from the connect.
            let table: serde_json::Value = serde_json::from_str(include_str!(
                "../../src/shared/username-template-cases.json"
            ))
            .unwrap();
            let users: Vec<String> = if server.contains("{username}") {
                table["cases"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|c| c["url"].is_string())
                    .map(|c| c["user"].as_str().unwrap().to_string())
                    .collect()
            } else {
                vec!["alice".to_string()]
            };
            for user in &users {
                let user = user.as_str();
                // Puter signs in with an API token: one guard refuses an
                // email in the username field on connect and on both exports,
                // so the email case asserts the same refusal three times
                // instead of the URL equality below.
                if *id == "puter-webdav" && user.contains('@') {
                    let err = webdav_connect_url(id, "", *port, user).unwrap_err();
                    assert!(
                        err.contains("not your email address"),
                        "connect {id} {user}: {err}"
                    );
                    let mut rserver =
                        server_with(id, "webdav", "", *port, Some(id), serde_json::json!({}));
                    rserver.username = user.to_string();
                    let (outcome, conf) = export_to_string(&[rserver], "matrix");
                    assert_eq!(outcome.exported, 0, "rclone {id} {user}: {conf}");
                    assert!(
                        outcome
                            .skipped
                            .iter()
                            .any(|s| s.name == *id && s.reason.contains("not your email address")),
                        "rclone skip {id} {user}: {:?} conf: {conf}",
                        outcome.skipped
                    );
                    let duck_server: crate::cyberduck_import::CyberduckExportServer =
                        serde_json::from_value(serde_json::json!({
                            "id": id, "name": id, "host": "", "port": port, "username": user,
                            "protocol": "webdav", "providerId": id
                        }))
                        .unwrap();
                    let dir = tempfile::tempdir().unwrap();
                    let duck_outcome = crate::cyberduck_import::export_cyberduck(
                        &[duck_server],
                        &std::collections::HashMap::new(),
                        dir.path(),
                    )
                    .unwrap();
                    assert_eq!(
                        duck_outcome.exported, 0,
                        "cyberduck {id} {user}: {:?}",
                        duck_outcome.skipped
                    );
                    assert!(
                        duck_outcome
                            .skipped
                            .iter()
                            .any(|s| s.name == *id && s.reason.contains("not your email address")),
                        "cyberduck skip {id} {user}: {:?}",
                        duck_outcome.skipped
                    );
                    continue;
                }
                let expected =
                    crate::connection_manifest::expand_username_in_url(server, user).unwrap();
                let connect = webdav_connect_url(id, "", *port, user).unwrap();
                let norm = |u: &str| u.trim_end_matches('/').to_string();
                // A server written with its scheme is dialled as written; a
                // bare host (Filen Desktop's local server) gets the scheme
                // and port the connect derives, which the exports must match.
                if server.contains("://") {
                    assert_eq!(norm(&connect), norm(&expected), "connect {id} {user}");
                } else {
                    assert!(
                        connect.contains(&expected),
                        "connect {id} {user}: {connect}"
                    );
                }

                let mut rserver =
                    server_with(id, "webdav", "", *port, Some(id), serde_json::json!({}));
                rserver.username = user.to_string();
                let (outcome, conf) = export_to_string(&[rserver], "matrix");
                if user.trim() != user {
                    // rclone would read `user = alice ` back as `alice`: the
                    // profile is refused (`edge_space_problem`); Cyberduck's
                    // plist keeps the spaces and exports it below.
                    assert_eq!(outcome.exported, 0, "rclone {id} {user:?}: {conf}");
                    assert!(
                        outcome.skipped[0]
                            .reason
                            .starts_with("its user name starts or ends in a space"),
                        "rclone {id} {user:?}: {:?}",
                        outcome.skipped
                    );
                } else {
                    assert_eq!(outcome.exported, 1, "rclone {id} {user}: {conf}");
                    let url = section_of(&conf, id)
                        .lines()
                        .find_map(|l| l.strip_prefix("url = "))
                        .unwrap_or_else(|| panic!("no url for {id}:\n{conf}"));
                    assert_eq!(norm(url), norm(&connect), "rclone {id} {user}");
                    if *id == "puter-webdav" {
                        // The account is in the URL; the wire user is the
                        // literal `-token`, never the account (401 otherwise).
                        assert!(
                            conf.contains("user = -token"),
                            "rclone {id} {user}: no 'user = -token':\n{conf}"
                        );
                    }
                }

                let duck_server: crate::cyberduck_import::CyberduckExportServer =
                    serde_json::from_value(serde_json::json!({
                        "id": id, "name": id, "host": "", "port": port, "username": user,
                        "protocol": "webdav", "providerId": id
                    }))
                    .unwrap();
                let dir = tempfile::tempdir().unwrap();
                let duck_outcome = crate::cyberduck_import::export_cyberduck(
                    &[duck_server],
                    &std::collections::HashMap::new(),
                    dir.path(),
                )
                .unwrap();
                assert_eq!(
                    duck_outcome.exported, 1,
                    "cyberduck {id} {user}: {:?}",
                    duck_outcome.skipped
                );
                let file = std::fs::read_dir(dir.path())
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path();
                let duck = std::fs::read_to_string(file).unwrap();
                assert_eq!(
                    norm(&duck_url(&duck)),
                    norm(&connect),
                    "cyberduck {id} {user}:\n{duck}"
                );
                if *id == "puter-webdav" {
                    // Same wire user as the rclone export: the bookmark's
                    // Username is `-token`, the account is in the Hostname.
                    assert!(
                        duck.contains("<key>Username</key>\n\t<string>-token</string>"),
                        "cyberduck {id} {user}: no '-token' username:\n{duck}"
                    );
                }
            }
            if server.contains("{username}") {
                assert!(
                    webdav_connect_url(id, "", *port, "")
                        .unwrap_err()
                        .contains(crate::connection_manifest::USERNAME_TEMPLATE_MISSING),
                    "connect {id} blank user"
                );
                let mut rserver =
                    server_with(id, "webdav", "", *port, Some(id), serde_json::json!({}));
                rserver.username = String::new();
                let (outcome, conf) = export_to_string(&[rserver], "matrix-blank");
                assert_eq!(outcome.exported, 0, "rclone {id} blank user: {conf}");
                assert!(
                    !conf.contains("{username}") && !conf.contains("//\n"),
                    "{conf}"
                );
                let duck_server: crate::cyberduck_import::CyberduckExportServer =
                    serde_json::from_value(serde_json::json!({
                        "id": id, "name": id, "host": "", "port": port, "username": "",
                        "protocol": "webdav", "providerId": id
                    }))
                    .unwrap();
                let dir = tempfile::tempdir().unwrap();
                let duck_outcome = crate::cyberduck_import::export_cyberduck(
                    &[duck_server],
                    &std::collections::HashMap::new(),
                    dir.path(),
                )
                .unwrap();
                assert_eq!(duck_outcome.exported, 0, "cyberduck {id} blank user");
            }
        }
    }

    /// A `{username}` template only in `basePath` is part of the URL the export
    /// writes: with a blank user name the profile is skipped with the reason,
    /// never written unresolved and counted as exported.
    #[test]
    fn a_username_template_in_base_path_alone_is_checked_like_the_host() {
        let mut server = server_with(
            "base-template",
            "webdav",
            "https://dav.example.test",
            443,
            None,
            serde_json::json!({ "basePath": "/dav/{username}/" }),
        );
        server.username = String::new();
        let (outcome, conf) = export_to_string(&[server], "base-template");
        assert_eq!(outcome.exported, 0, "{conf}");
        assert!(!conf.contains("url = "), "{conf}");
        assert!(
            outcome.skipped.iter().any(|s| s
                .reason
                .contains(crate::connection_manifest::USERNAME_TEMPLATE_MISSING)),
            "{:?}",
            outcome.skipped
        );
    }

    /// CodeRabbit (CLI deep, #1574): an imported crypt target takes
    /// precedence over the scope, so its path is filled with the start
    /// folder's; the remote name is kept, and a user name that cannot fill
    /// it refuses the profile.
    #[test]
    fn options_with_filled_folders_fills_the_imported_crypt_target() {
        let server = |user: &str, crypt: bool, target: &str| {
            let mut s = server_with(
                "crypt-target",
                "sftp",
                "nas.example.test",
                22,
                None,
                serde_json::json!({
                    "initial_path": "/home/{username}/vault",
                    "rcloneCryptEnabled": crypt,
                    "rcloneCryptRemote": target,
                }),
            );
            s.username = user.to_string();
            s
        };
        let filled = |user: &str, crypt: bool, target: &str| {
            options_with_filled_folders(&server(user, crypt, target)).map(|o| o.unwrap())
        };
        let o = filled("alice", true, "old:/home/{username}/vault").unwrap();
        assert_eq!(o["initial_path"], "/home/alice/vault");
        assert_eq!(o["rcloneCryptRemote"], "old:/home/alice/vault");
        assert_eq!(
            filled("alice", true, "/home/{username}/vault").unwrap()["rcloneCryptRemote"],
            "/home/alice/vault"
        );
        assert_eq!(
            filled("alice", true, "old:").unwrap()["rcloneCryptRemote"],
            "old:"
        );
        // The final crypt target the export writes is the filled folder.
        let o = filled("alice", true, "old:/home/{username}/vault").unwrap();
        assert_eq!(
            crypt_export_remote_target("nas", "nas", None, None, &o),
            "nas:/home/alice/vault"
        );
        // A disabled crypt is not exported: its target stays as stored.
        assert_eq!(
            filled("alice", false, "old:/home/{username}/vault").unwrap()["rcloneCryptRemote"],
            "old:/home/{username}/vault"
        );
        assert!(filled("a/b", true, "old:/vault/{username}").is_err());
    }

    /// CodeRabbit (CLI deep, #1574): a host that carries its own path makes
    /// the export ignore `basePath` (the WebDAV section writes the host
    /// alone), so a stale `{username}` there does not refuse a profile whose
    /// written URL has nothing to fill.
    #[test]
    fn a_stale_base_path_template_beside_a_host_path_does_not_refuse_the_export() {
        let mut server = server_with(
            "own-path",
            "webdav",
            "https://dav.example.test/remote.php/dav/files/team/",
            443,
            None,
            serde_json::json!({ "basePath": "/dav/{username}/" }),
        );
        server.username = String::new();
        let (outcome, conf) = export_to_string(&[server], "own-path");
        assert_eq!(outcome.exported, 1, "{conf}");
        assert!(
            conf.contains("url = https://dav.example.test/remote.php/dav/files/team/"),
            "{conf}"
        );
        assert!(!conf.contains("{username}"), "{conf}");
    }

    /// A disabled rclone-crypt overlay with a stale `{username}` scope does not
    /// block the clear remote: only an exported overlay's scope must fill.
    #[test]
    fn a_disabled_crypt_overlay_scope_does_not_block_the_clear_remote() {
        let mut server = server_with(
            "disabled-crypt",
            "webdav",
            "https://dav.example.test/dav/",
            443,
            None,
            serde_json::json!({
                "rcloneCryptEnabled": false,
                "rcloneCryptOverlayScope": "/{username}/vault"
            }),
        );
        server.username = String::new();
        let (outcome, conf) = export_to_string(&[server.clone()], "disabled-crypt");
        assert_eq!(outcome.exported, 1, "{conf}");
        assert!(
            conf.contains("url = https://dav.example.test/dav"),
            "{conf}"
        );
        // The same scope on an enabled overlay is refused.
        server.options = Some(serde_json::json!({
            "rcloneCryptEnabled": true,
            "rcloneCryptOverlayScope": "/{username}/vault"
        }));
        let (outcome, conf) = export_to_string(&[server], "enabled-crypt");
        assert_eq!(outcome.exported, 0, "{conf}");
    }

    fn server_with(
        name: &str,
        protocol: &str,
        host: &str,
        port: u32,
        provider_id: Option<&str>,
        options: serde_json::Value,
    ) -> RcloneExportServer {
        RcloneExportServer {
            id: name.to_string(),
            name: name.to_string(),
            host: host.to_string(),
            port,
            username: "alice".to_string(),
            protocol: Some(protocol.to_string()),
            options: Some(options),
            provider_id: provider_id.map(str::to_string),
        }
    }

    fn section_of<'a>(conf: &'a str, name: &str) -> &'a str {
        let header = format!("[{name}]\n");
        let start = conf
            .find(&header)
            .unwrap_or_else(|| panic!("no [{name}]:\n{conf}"));
        let body = &conf[start + header.len()..];
        &body[..body.find("\n[").map(|i| i + 1).unwrap_or(body.len())]
    }

    fn import_section(conf: &str, name: &str) -> MappedProfile {
        let sections = parse_rclone_conf(conf);
        map_remote(name, &sections[name], None, ImportSourceKind::RcloneFile)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    fn option_of<'a>(profile: &'a MappedProfile, key: &str) -> Option<&'a serde_json::Value> {
        profile.options.as_ref().and_then(|o| o.get(key))
    }

    #[test]
    fn a_profile_that_skips_certificate_checks_keeps_skipping_them_in_rclone_and_back() {
        let off = |extra: serde_json::Value| {
            let mut o = serde_json::json!({ "verifyCert": false });
            o.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            o
        };
        let servers = vec![
            server_with(
                "ftps",
                "ftp",
                "ftp.example.test",
                21,
                None,
                off(serde_json::json!({ "tlsMode": "explicit" })),
            ),
            server_with(
                "dav",
                "webdav",
                "dav.example.test",
                443,
                None,
                off(serde_json::json!({})),
            ),
            server_with(
                "obj",
                "s3",
                "s3.example.test",
                443,
                Some("custom-s3"),
                off(serde_json::json!({ "endpoint": "https://s3.example.test" })),
            ),
            server_with(
                "sw",
                "swift",
                "https://auth.example.test/v3",
                443,
                None,
                off(serde_json::json!({})),
            ),
        ];
        let (outcome, conf) = export_to_string(&servers, "cert-off");
        assert_eq!(outcome.exported, 4, "{:?}\n{conf}", outcome.skipped);
        // The FTP backend has the option itself; the others only through the
        // `override.` form, since rclone ignores the bare key there.
        assert!(
            section_of(&conf, "ftps").contains("\nno_check_certificate = true\n"),
            "{conf}"
        );
        for name in ["dav", "obj", "sw"] {
            let section = section_of(&conf, name);
            assert!(
                section.contains("override.no_check_certificate = true"),
                "{name}:\n{conf}"
            );
            assert!(
                !section.contains("\nno_check_certificate"),
                "{name}: bare key is ignored by rclone:\n{conf}"
            );
        }
        for name in ["ftps", "dav", "obj", "sw"] {
            assert_eq!(
                option_of(&import_section(&conf, name), "verifyCert"),
                Some(&serde_json::Value::Bool(false)),
                "{name} must come back with verification off"
            );
        }
    }

    #[test]
    fn verification_left_on_writes_no_certificate_switch() {
        let servers = vec![
            server_with(
                "ftps",
                "ftp",
                "ftp.example.test",
                21,
                None,
                serde_json::json!({ "tlsMode": "explicit" }),
            ),
            // Cleartext FTP has no certificate to skip.
            server_with(
                "plain",
                "ftp",
                "ftp.example.test",
                21,
                None,
                serde_json::json!({ "verifyCert": false }),
            ),
            server_with(
                "dav",
                "webdav",
                "dav.example.test",
                443,
                None,
                serde_json::json!({}),
            ),
        ];
        let (_, conf) = export_to_string(&servers, "cert-on");
        assert!(!conf.contains("no_check_certificate"), "{conf}");
        assert_eq!(
            option_of(&import_section(&conf, "ftps"), "verifyCert"),
            None
        );
    }

    #[test]
    fn a_swift_profile_exports_the_auth_url_the_provider_dials() {
        let servers = vec![
            // Blomp's preset keeps the auth URL as the host, which is where
            // `SwiftConfig::from_provider_config` reads it.
            server_with(
                "blomp",
                "swift",
                "https://authenticate.blomp.com",
                443,
                Some("blomp"),
                serde_json::json!({}),
            ),
            server_with(
                "bare",
                "swift",
                "keystone.example.test",
                443,
                None,
                serde_json::json!({}),
            ),
            // No host: the URL the profile carries in `options.endpoint`.
            server_with(
                "opt",
                "swift",
                "",
                443,
                None,
                serde_json::json!({ "endpoint": "https://id.example.test/v3" }),
            ),
            server_with("none", "swift", "", 443, None, serde_json::json!({})),
        ];
        let (outcome, conf) = export_to_string(&servers, "swift-auth");
        // rclone refuses an auth URL with no version in it, where AeroFTP
        // probes; Blomp is Keystone v2 under the fixed tenant `storage`.
        let blomp_section = section_of(&conf, "blomp");
        assert!(
            blomp_section.contains("auth = https://authenticate.blomp.com/v2.0\n"),
            "{conf}"
        );
        assert!(blomp_section.contains("tenant = storage\n"), "{conf}");
        assert!(
            section_of(&conf, "bare").contains("auth = https://keystone.example.test\n"),
            "{conf}"
        );
        assert!(!section_of(&conf, "bare").contains("tenant ="), "{conf}");
        // An unversioned root that is not Blomp cannot be guessed: say so.
        assert!(
            conf.contains("'bare': the auth URL names no Keystone version"),
            "{conf}"
        );
        assert!(
            !conf.contains("'opt': the auth URL names no Keystone version"),
            "{conf}"
        );
        assert!(
            section_of(&conf, "opt").contains("auth = https://id.example.test/v3\n"),
            "{conf}"
        );
        assert!(!conf.contains("[none]"), "{conf}");
        assert!(
            outcome
                .skipped
                .iter()
                .any(|s| s.name == "none" && s.reason.contains("auth URL")),
            "{:?}",
            outcome.skipped
        );
        // And it imports, as Blomp, where it used to be refused for "no auth URL".
        let blomp = import_section(&conf, "blomp");
        assert_eq!(blomp.provider_id.as_deref(), Some("blomp"));
        assert_eq!(
            import_section(&conf, "bare").provider_id.as_deref(),
            Some("custom-swift")
        );
    }

    #[test]
    fn a_profile_without_a_host_is_skipped_with_the_reason_not_written_as_https_colon() {
        for proto in ["webdav", "ftp", "ftps", "sftp"] {
            let servers = vec![server_with(
                "nohost",
                proto,
                "  ",
                443,
                None,
                serde_json::json!({}),
            )];
            let (outcome, conf) = export_to_string(&servers, &format!("nohost-{proto}"));
            assert_eq!(outcome.exported, 0, "{proto}:\n{conf}");
            assert!(!conf.contains("[nohost]"), "{proto}:\n{conf}");
            assert!(
                outcome.skipped[0].reason.contains("no host"),
                "{proto}: {:?}",
                outcome.skipped
            );
        }
    }

    #[test]
    fn webdav_alias_path_is_relative_to_the_collection_the_url_opens() {
        let nc = "https://cloud.example.test/remote.php/dav/files/alice/";
        assert_eq!(
            webdav_alias_path(nc, "/remote.php/dav/files/{username}/", "alice"),
            ""
        );
        assert_eq!(
            webdav_alias_path(nc, "/remote.php/dav/files/alice", "alice"),
            ""
        );
        assert_eq!(
            webdav_alias_path(nc, "/remote.php/dav/files/{username}/Photos/2026", "alice"),
            "Photos/2026"
        );
        assert_eq!(
            webdav_alias_path("https://dav.example.test", "/docs/", "alice"),
            "docs"
        );
        assert_eq!(
            webdav_alias_path("https://dav.example.test:8443/dav", "/team", "alice"),
            "team"
        );
    }

    #[test]
    fn a_nextcloud_profile_starting_in_its_own_collection_carries_no_alias() {
        // TAB.DIGITAL stores the collection, `{username}` included, as both the
        // URL path and the start folder; the lab Nextcloud stores a bare host.
        let servers = vec![
            server_with(
                "tab",
                "webdav",
                "https://fie.example.test/remote.php/dav/files/{username}/",
                443,
                Some("tabdigital"),
                serde_json::json!({ "initial_path": "/remote.php/dav/files/{username}/" }),
            ),
            server_with(
                "lab",
                "webdav",
                "https://cloud.example.test",
                443,
                Some("nextcloud"),
                serde_json::json!({ "initial_path": "/remote.php/dav/files/alice/" }),
            ),
            server_with(
                "photos",
                "webdav",
                "https://cloud.example.test",
                443,
                Some("nextcloud"),
                serde_json::json!({ "initial_path": "/remote.php/dav/files/alice/Photos" }),
            ),
        ];
        let (_, conf) = export_to_string(&servers, "dav-alias");
        assert!(!conf.contains("[tab-path]"), "{conf}");
        assert!(!conf.contains("[lab-path]"), "{conf}");
        assert!(
            !conf.contains("{username}"),
            "the template must be resolved:\n{conf}"
        );
        assert!(
            section_of(&conf, "photos-path").contains("remote = photos:Photos\n"),
            "{conf}"
        );
    }

    #[test]
    fn an_absolute_crypt_scope_is_taken_relative_to_the_start_folder_alias() {
        let crypt = |scope: &str| {
            server_with(
                "nas",
                "sftp",
                "nas.example.test",
                22,
                None,
                serde_json::json!({
                    "initial_path": "/home/u/vault",
                    "rcloneCryptEnabled": true,
                    "rcloneCryptOverlayScope": scope,
                    "rcloneCryptPassword": "pw"
                }),
            )
        };
        // The app persists the scope absolute (`resolveOverlayScope`).
        let (_, conf) = export_to_string(&[crypt("/home/u/vault")], "crypt-scope-root");
        assert!(conf.contains("remote = nas-path:\n"), "{conf}");
        let (_, conf) = export_to_string(&[crypt("/home/u/vault/enc")], "crypt-scope-sub");
        assert!(conf.contains("remote = nas-path:/enc\n"), "{conf}");
        assert!(!conf.contains("/home/u/vault/home/u/vault"), "{conf}");
        assert!(
            !conf.contains("nas-path:/home/u/vault"),
            "the folder inside itself:\n{conf}"
        );
    }

    #[test]
    fn an_sftp_crypt_under_the_login_folder_opens_where_the_profile_does() {
        // The app saves the scope from `~/projects` as `/~/projects`
        // (`resolveOverlayScope`); the alias holds `projects`.
        let crypt = |start: &str, scope: &str| {
            server_with(
                "nas",
                "sftp",
                "nas.example.test",
                22,
                None,
                serde_json::json!({
                    "initial_path": start,
                    "rcloneCryptEnabled": true,
                    "rcloneCryptOverlayScope": scope,
                    "rcloneCryptPassword": "pw"
                }),
            )
        };
        let remote_of = |start: &str, scope: &str| {
            let (_, conf) = export_to_string(&[crypt(start, scope)], "crypt-login-folder");
            conf.lines()
                .skip_while(|line| *line != "type = crypt")
                .find_map(|line| line.strip_prefix("remote = "))
                .unwrap_or_else(|| panic!("no crypt remote:\n{conf}"))
                .to_string()
        };
        assert_eq!(remote_of("~/projects", "/~/projects"), "nas-path:");
        assert_eq!(
            remote_of("~/projects", "/~/projects/vault"),
            "nas-path:/vault"
        );
        assert_eq!(
            remote_of("~/projects", "/vault"),
            "nas-path:/vault",
            "an older scope relative to the start folder"
        );
        // `~` alone: no alias, the crypt wraps the login folder itself.
        assert_eq!(remote_of("~", "/~"), "nas:");
        assert_eq!(remote_of("~", "/~/vault"), "nas:vault");
        // The form the app saves now (`~/projects`), for a start folder under
        // `~`, a relative one (SFTP opens it under the login folder) and none.
        assert_eq!(remote_of("~/projects", "~/projects"), "nas-path:");
        assert_eq!(
            remote_of("~/projects", "~/projects/vault"),
            "nas-path:/vault"
        );
        assert_eq!(remote_of("projects", "~/projects/vault"), "nas-path:/vault");
        assert_eq!(remote_of("~", "~/vault"), "nas:vault");
        assert_eq!(remote_of("", "~/vault"), "nas:vault");
        assert_eq!(remote_of("", "~"), "nas:");
        assert_eq!(remote_of("", "/srv/vault"), "nas:/srv/vault");
        // #1523 Greptile: a scope under the login folder is read from it
        // whatever the start folder is. Over the alias of `/` it was
        // `nas-path:/~/vault`, a folder named `~` at the root.
        assert_eq!(remote_of("/", "~/vault"), "nas:vault");
        assert_eq!(remote_of("/srv", "~/vault"), "nas:vault");
        assert_eq!(remote_of("/srv", "~/srv/x"), "nas:srv/x");
        assert_eq!(remote_of("/", "~"), "nas:");
        assert_eq!(remote_of("projects", "~/other"), "nas:other");
        assert_eq!(remote_of("~/projects", "~/other"), "nas:other");
        // A space at the start is part of the folder name.
        assert_eq!(remote_of("~/ docs", "~/ docs"), "nas-path:");
        assert_eq!(remote_of("~/ docs", "~/ docs/vault"), "nas-path:/vault");
        // An absolute scope keeps its meaning under an absolute start folder.
        assert_eq!(remote_of("/srv", "/srv/vault"), "nas-path:/vault");
        assert_eq!(sftp_login_relative_scope("/~x/vault"), None);
        assert_eq!(sftp_login_relative_scope("/srv/~"), None);
    }

    #[test]
    fn an_imported_sftp_crypt_target_keeps_its_login_or_root_form() {
        // #1523 CodeRabbit: rclone's sftp opens `nas:docs` under the login
        // folder and `nas:/docs` from the root. The imported target was taken
        // from the root (`nas:/docs`), and once a login-relative scope moved
        // the crypt off the start folder's alias, from inside it
        // (`nas-path:/docs`, which is `/srv/docs`).
        let crypt = |start: &str, imported: &str, scope: Option<&str>| {
            let mut o = serde_json::json!({
                "initial_path": start,
                "rcloneCryptEnabled": true,
                "rcloneCryptRemote": imported,
                "rcloneCryptPassword": "pw"
            });
            if let Some(scope) = scope {
                o["rcloneCryptOverlayScope"] = serde_json::Value::String(scope.to_string());
            }
            server_with("nas", "sftp", "nas.example.test", 22, None, o)
        };
        let remote_of = |start: &str, imported: &str, scope: Option<&str>| {
            let (_, conf) = export_to_string(&[crypt(start, imported, scope)], "crypt-imported");
            conf.lines()
                .skip_while(|line| *line != "type = crypt")
                .find_map(|line| line.strip_prefix("remote = "))
                .unwrap_or_else(|| panic!("no crypt remote:\n{conf}"))
                .to_string()
        };
        // The absolute form, over an absolute start folder it lies beside,
        // whatever scope the profile carries: the imported target comes first.
        assert_eq!(remote_of("/srv", "nas:/docs", Some("~/vault")), "nas:/docs");
        assert_eq!(remote_of("/srv", "nas:/docs", Some("/docs")), "nas:/docs");
        assert_eq!(remote_of("/srv", "nas:/docs", None), "nas:/docs");
        assert_eq!(remote_of("~", "nas:/docs", Some("/docs")), "nas:/docs");
        assert_eq!(remote_of("/", "nas:/docs", Some("/docs")), "nas-path:/docs");
        assert_eq!(
            remote_of("/srv", "nas:/srv/vault", Some("/srv/vault")),
            "nas-path:/vault"
        );
        // The relative form stays under the login folder.
        assert_eq!(remote_of("/srv", "nas:docs", Some("~/docs")), "nas:docs");
        assert_eq!(remote_of("/srv", "nas:docs", None), "nas:docs");
        assert_eq!(remote_of("/", "nas:docs", Some("~/docs")), "nas:docs");
        assert_eq!(remote_of("~", "nas:docs", Some("~/docs")), "nas:docs");
        assert_eq!(remote_of("", "nas:docs", Some("~/docs")), "nas:docs");
        assert_eq!(remote_of("/srv", "nas:", None), "nas:");
        // As imported: the start folder is the crypt's (`apply_rclone_start_folder`).
        assert_eq!(remote_of("~/docs", "nas:docs", None), "nas-path:");
        assert_eq!(remote_of("~/ docs", "nas: docs", None), "nas-path:");
        assert_eq!(
            remote_of("~/p", "nas:p/vault", Some("~/p/vault")),
            "nas-path:/vault"
        );
        assert_eq!(remote_of("~", "nas:", None), "nas:");
    }

    #[test]
    fn a_webdav_crypt_scope_saved_on_the_server_path_is_taken_from_the_collection() {
        // The app saves the scope as a server path; rclone's remote and the
        // start-folder alias begin at the collection the URL opens.
        let crypt = |scope: &str| {
            server_with(
                "dav",
                "webdav",
                "https://cloud.example.test",
                443,
                Some("nextcloud"),
                serde_json::json!({
                    "initial_path": "/remote.php/dav/files/alice/docs",
                    "rcloneCryptEnabled": true,
                    "rcloneCryptOverlayScope": scope,
                    "rcloneCryptPassword": "pw"
                }),
            )
        };
        let (_, conf) = export_to_string(
            &[crypt("/remote.php/dav/files/alice/docs")],
            "dav-crypt-root",
        );
        assert!(
            section_of(&conf, "dav-path").contains("remote = dav:docs\n"),
            "{conf}"
        );
        assert!(conf.contains("remote = dav-path:\n"), "{conf}");
        let (_, conf) = export_to_string(
            &[crypt("/remote.php/dav/files/alice/docs/vault")],
            "dav-crypt-sub",
        );
        assert!(conf.contains("remote = dav-path:/vault\n"), "{conf}");
        assert!(
            !conf.contains("dav-path:/remote.php"),
            "the collection written twice:\n{conf}"
        );
    }

    #[test]
    fn an_sftp_root_start_folder_survives_the_round_trip() {
        // AeroFTP opens `/` at the server root and no start folder at the
        // login folder; rclone's `nas:` is the login folder, `nas:/` the root.
        let servers = vec![
            server_with(
                "root",
                "sftp",
                "nas.example.test",
                22,
                None,
                serde_json::json!({ "initial_path": "/" }),
            ),
            server_with(
                "home",
                "sftp",
                "nas.example.test",
                22,
                None,
                serde_json::json!({}),
            ),
        ];
        let (_, conf) = export_to_string(&servers, "sftp-root");
        assert!(
            section_of(&conf, "root-path").contains("remote = root:/\n"),
            "{conf}"
        );
        assert!(!conf.contains("[home-path]"), "{conf}");
        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-sftp-root-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).expect("import");
        std::fs::remove_file(&path).ok();
        let initial = |name: &str| {
            result
                .servers
                .iter()
                .find(|s| s.name == name)
                .unwrap()
                .initial_path
                .clone()
        };
        assert_eq!(initial("root").as_deref(), Some("/"));
        assert_eq!(initial("home"), None);

        // A foreign alias at the root says the same.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "[nas]\ntype = sftp\nhost = nas.example.test\nuser = u\n\n[top]\ntype = alias\nremote = nas:/\n",
        )
        .unwrap();
        let result = import_rclone(&path).expect("import");
        let top = result.servers.iter().find(|s| s.name == "top").unwrap();
        assert_eq!(top.initial_path.as_deref(), Some("/"));
    }

    #[test]
    fn a_b2_bucket_travels_as_the_alias_path_both_ways() {
        let servers = vec![server_with(
            "b2",
            "backblaze",
            "api.backblazeb2.com",
            443,
            Some("backblaze-native"),
            serde_json::json!({ "bucket": "media" }),
        )];
        let (_, conf) = export_to_string(&servers, "b2-bucket");
        assert!(
            section_of(&conf, "b2-media").contains("type = alias\nremote = b2:media\n"),
            "{conf}"
        );
        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-b2-bucket-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).expect("import");
        std::fs::remove_file(&path).ok();
        let names: Vec<&str> = result.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["b2"], "the alias folds back: {names:?}");
        let bucket_of = |server: &ServerProfileExport| {
            server
                .options
                .as_ref()
                .and_then(|o| o.get("bucket"))
                .and_then(|b| b.as_str())
                .map(str::to_string)
        };
        assert_eq!(bucket_of(&result.servers[0]).as_deref(), Some("media"));

        // A foreign alias into a bucket: the first segment is the bucket.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "[b2]\ntype = b2\naccount = a\nkey = k\n\n[photos]\ntype = alias\nremote = b2:media/photos\n",
        )
        .unwrap();
        let result = import_rclone(&path).expect("import");
        let photos = result.servers.iter().find(|s| s.name == "photos").unwrap();
        assert_eq!(bucket_of(photos).as_deref(), Some("media"));
        assert_eq!(photos.initial_path.as_deref(), Some("/photos"));
    }

    /// Every `[section]` header of an exported file.
    fn section_headers(conf: &str) -> Vec<&str> {
        conf.lines()
            .filter_map(|l| l.strip_prefix('[').and_then(|l| l.strip_suffix(']')))
            .collect()
    }

    #[test]
    fn a_dotted_name_never_takes_another_profile_name() {
        // `Lab.x` gives up its dot, but `Lab-x` is a real profile: taken as it
        // was, the real one moved to `Lab-x-2`.
        let lab = |name: &str, host: &str| {
            server_with(name, "ftp", host, 21, None, serde_json::json!({}))
        };
        let servers = vec![
            lab("Lab", "lab.test"),
            lab("Lab.x", "dotted.test"),
            lab("Lab-x", "real.test"),
        ];
        let (_, conf) = export_to_string(&servers, "dotted-reserved");
        assert!(
            section_of(&conf, "Lab-x").contains("host = real.test"),
            "{conf}"
        );
        assert!(
            !section_of(&conf, "Lab-x").contains("dotted.test"),
            "{conf}"
        );
        assert!(conf.contains("host = dotted.test"), "{conf}");

        // An overlay name may not become the ancestor of a profile written
        // later: `vault` before `vault.team` renamed that profile.
        let servers = vec![
            export_server(
                "nas",
                "ftp",
                Some(serde_json::json!({
                    "rcloneCryptEnabled": true,
                    "rcloneCryptOverlayName": "vault",
                    "rcloneCryptPassword": "topsecret",
                })),
            ),
            export_server("vault.team", "ftp", None),
        ];
        let (outcome, conf) = export_to_string(&servers, "dotted-overlay");
        assert!(conf.contains("[vault.team]\ntype = ftp"), "{conf}");
        assert!(!conf.contains("[vault]\n"), "{conf}");
        assert!(
            outcome.skipped.iter().any(|s| s.name == "nas"),
            "{:?}",
            outcome.skipped
        );
    }

    #[test]
    fn no_exported_section_reads_another_through_a_dotted_name() {
        // Codex review RCB-01: rclone reads a key `[Lab.x]` lacks from
        // `[Lab]`, so the child logged in to its own host with the parent's
        // password. No two sections may be ancestor and descendant, in either
        // order of the profiles, and a generated alias may not become one.
        let lab = |name: &str, host: &str| {
            let mut s = server_with(name, "ftp", host, 21, None, serde_json::json!({}));
            s.id = format!("{name}-id");
            s
        };
        for servers in [
            vec![
                lab("Lab", "legit.test"),
                lab("Lab.attacker", "attacker.test"),
            ],
            vec![
                lab("Lab.attacker", "attacker.test"),
                lab("Lab", "legit.test"),
            ],
            vec![
                lab("nas", "nas.test"),
                server_with(
                    "nas-path.x",
                    "ftp",
                    "x.test",
                    21,
                    None,
                    serde_json::json!({}),
                ),
                server_with(
                    "nas",
                    "sftp",
                    "nas.test",
                    22,
                    None,
                    serde_json::json!({ "initial_path": "/data" }),
                ),
            ],
        ] {
            let (_, conf) = export_with_passwords(&servers, &[("Lab-id", "OWNER")], "dotted");
            let headers = section_headers(&conf);
            for a in &headers {
                for b in &headers {
                    assert!(
                        !b.starts_with(&format!("{a}.")),
                        "[{b}] would read the keys it lacks from [{a}]:\n{conf}"
                    );
                }
            }
        }
        let (_, conf) = export_with_passwords(
            &[
                lab("Lab", "legit.test"),
                lab("Lab.attacker", "attacker.test"),
            ],
            &[("Lab-id", "OWNER")],
            "dotted-name",
        );
        assert!(
            section_of(&conf, "Lab-attacker").contains("host = attacker.test\n"),
            "{conf}"
        );
        assert!(
            !section_of(&conf, "Lab-attacker").contains("pass ="),
            "{conf}"
        );
        // A dotted name with no section above it keeps its dots.
        let (_, conf) = export_to_string(&[lab("ftp.example.com", "h.test")], "dotted-alone");
        assert!(conf.contains("[ftp.example.com]\n"), "{conf}");
    }

    #[test]
    fn an_import_that_would_expand_past_the_budget_is_refused() {
        // Codex review RCB-02: every alias is mapped from the section it opens,
        // so its secrets are copied once per alias.
        let mut sections: HashMap<String, RcloneRemote> = HashMap::new();
        let mut base = RcloneRemote::new();
        base.insert("type".into(), "s3".into());
        base.insert("secret_access_key".into(), "A".repeat(1024 * 1024));
        sections.insert("base".into(), base);
        let alias = |n: usize, sections: &mut HashMap<String, RcloneRemote>| {
            for i in 0..n {
                let mut a = RcloneRemote::new();
                a.insert("type".into(), "alias".into());
                a.insert("remote".into(), "base:".into());
                sections.insert(format!("a{i}"), a);
            }
        };
        alias(40, &mut sections);
        assert!(check_rclone_expansion(&sections, ImportSourceKind::RcloneFile).is_ok());
        alias(80, &mut sections);
        let err = check_rclone_expansion(&sections, ImportSourceKind::RcloneFile).unwrap_err();
        assert!(err.contains("expands to more than"), "{err}");
    }

    #[test]
    fn an_obscured_secret_keeps_its_line_breaks_through_the_export() {
        // Codex review RCB-04: the CR/LF strip for raw INI values changed the
        // crypt key material, and the key passphrase, before obscuring.
        let servers = vec![server_with(
            "demo",
            "sftp",
            "example.test",
            22,
            None,
            serde_json::json!({
                "private_key_path": "/keys/demo",
                "key_passphrase": "pass\nphrase",
                "rcloneCryptEnabled": true,
                "rcloneCryptPassword": "first\nsecond",
                "rcloneCryptPassword2": "salt\r\nvalue"
            }),
        )];
        let (_, conf) = export_to_string(&servers, "obscured-crlf");
        let value = |section: &str, key: &str| {
            section_of(&conf, section)
                .lines()
                .find_map(|l| l.strip_prefix(&format!("{key} = ")))
                .map(|v| reveal_obscured(v).expect("reveal"))
        };
        assert_eq!(
            value("demo-crypt", "password").as_deref(),
            Some("first\nsecond")
        );
        assert_eq!(
            value("demo-crypt", "password2").as_deref(),
            Some("salt\r\nvalue")
        );
        assert_eq!(
            value("demo", "key_file_pass").as_deref(),
            Some("pass\nphrase")
        );
        // The file still has one key per line.
        assert!(conf.lines().all(|l| !l.contains('\r')), "{conf}");
    }

    #[test]
    fn a_crypt_over_an_oauth_remote_keeps_the_app_of_the_remote_it_opens() {
        let password = obscure_password("pw").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            format!(
                "[z-drive]\ntype = drive\nclient_id = APP_A\nclient_secret = SECRET_A\n\
                 token = {{\"access_token\":\"AT\",\"refresh_token\":\"RT\",\"expiry\":\"2030-01-01T00:00:00Z\"}}\n\n\
                 [a-vault]\ntype = crypt\nremote = z-drive:\npassword = {password}\n"
            ),
        )
        .unwrap();
        let result = import_rclone(&path).unwrap();
        let id = result_app(&result, "a-vault");
        let secrets = result.provider_secrets.get(&id).expect("the app");
        assert_eq!(secrets.oauth_client_id.as_deref(), Some("APP_A"));
        assert_eq!(secrets.oauth_client_secret.as_deref(), Some("SECRET_A"));
    }

    #[test]
    fn a_key_file_that_expands_past_path_max_refuses_the_import() {
        let key = "${RCLONE_CONFIG_DIR}".repeat(1000);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            format!("[nas]\ntype = sftp\nhost = nas.example.test\nuser = u\nkey_file = {key}\n"),
        )
        .unwrap();
        let err = import_rclone(&path).err().expect("refused");
        assert!(err.contains("key_file of 'nas' expands past"), "{err}");
    }

    #[test]
    fn crypt_remotes_without_a_colon_count_against_the_expansion_budget() {
        // `remote = base` opens all of `base`, so each crypt copies its secret.
        let secret = "k".repeat(1024 * 1024);
        let mut conf =
            format!("[base]\ntype = s3\nprovider = AWS\nsecret_access_key = {secret}\n\n");
        for i in 0..70 {
            conf.push_str(&format!("[c{i}]\ntype = crypt\nremote = base\n\n"));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(&path, conf).unwrap();
        let err = import_rclone(&path).err().expect("refused");
        assert!(err.contains("expands to more than"), "{err}");
    }

    #[test]
    fn an_import_larger_than_the_cap_is_refused_while_reading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let cap = crate::bridge_shared::MAX_IMPORT_FILE_BYTES as usize;
        std::fs::write(&path, "#".repeat(cap + 1)).unwrap();
        let err = import_rclone(&path).err().expect("refused");
        assert!(err.contains("larger than"), "{err}");
    }

    #[test]
    fn import_keeps_the_fields_its_own_export_writes() {
        let key_pass = obscure_password("key-pass").expect("obscure");
        let conf = format!(
            "[key]\ntype = sftp\nhost = h.example.test\nuser = u\nkey_file = ~/.ssh/id_ed25519\nkey_file_pass = {key_pass}\n\n\
             [od]\ntype = onedrive\ndrive_id = D980DD4FB1784A97\ndrive_type = personal\nregion = global\n\n\
             [ali]\ntype = s3\nprovider = Alibaba\nendpoint = https://oss-eu-central-1.aliyuncs.com\naccess_key_id = a\nsecret_access_key = b\n\n\
             [tc]\ntype = s3\nprovider = TencentCOS\nendpoint = https://cos.ap-guangzhou.myqcloud.com\naccess_key_id = a\nsecret_access_key = b\n\n\
             [gcs]\ntype = s3\nprovider = GCS\nendpoint = https://storage.googleapis.com\naccess_key_id = a\nsecret_access_key = b\n"
        );
        let key = import_section(&conf, "key");
        assert_eq!(
            option_of(&key, "private_key_path").and_then(|v| v.as_str()),
            Some("~/.ssh/id_ed25519")
        );
        assert_eq!(
            option_of(&key, "key_passphrase").and_then(|v| v.as_str()),
            Some("key-pass")
        );
        let od = import_section(&conf, "od");
        for (k, v) in [
            ("drive_id", "D980DD4FB1784A97"),
            ("drive_type", "personal"),
            ("region", "global"),
        ] {
            assert_eq!(option_of(&od, k).and_then(|x| x.as_str()), Some(v), "{k}");
        }
        assert_eq!(
            import_section(&conf, "ali").provider_id.as_deref(),
            Some("alibaba-oss")
        );
        assert_eq!(
            import_section(&conf, "tc").provider_id.as_deref(),
            Some("tencent-cos")
        );
        assert_eq!(
            import_section(&conf, "gcs").provider_id.as_deref(),
            Some("google-cloud-storage")
        );
    }

    #[test]
    fn an_aeroftp_export_comes_back_opening_where_each_profile_opened() {
        let servers = vec![
            server_with(
                "nas",
                "sftp",
                "nas.example.test",
                22,
                None,
                serde_json::json!({ "initial_path": "/home/u/team" }),
            ),
            server_with(
                "site",
                "ftp",
                "ftp.example.test",
                21,
                None,
                serde_json::json!({ "initial_path": "/www/site" }),
            ),
            server_with(
                "obj",
                "s3",
                "s3.example.test",
                443,
                Some("custom-s3"),
                serde_json::json!({ "endpoint": "https://s3.example.test", "bucket": "media" }),
            ),
        ];
        let (outcome, conf) = export_to_string(&servers, "alias-fold");
        assert_eq!(outcome.profiles, 3, "{conf}");
        assert_eq!(outcome.exported, 6, "each profile and its alias:\n{conf}");
        assert!(
            conf.contains("type = alias"),
            "the export carries the folders as aliases:\n{conf}"
        );
        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-alias-fold-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).expect("import");
        std::fs::remove_file(&path).ok();
        let names: Vec<&str> = result.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["nas", "obj", "site"],
            "one profile each, no alias profiles: {names:?}"
        );
        assert!(result.skipped.is_empty(), "{:?}", result.skipped);
        let by = |n: &str| result.servers.iter().find(|s| s.name == n).unwrap();
        assert_eq!(by("nas").initial_path.as_deref(), Some("/home/u/team"));
        assert_eq!(by("site").initial_path.as_deref(), Some("/www/site"));
        assert_eq!(
            by("obj")
                .options
                .as_ref()
                .and_then(|o| o.get("bucket"))
                .and_then(|b| b.as_str()),
            Some("media")
        );
    }

    #[test]
    fn a_pinned_container_reaches_rclone_through_an_alias_and_comes_back_pinned() {
        // rclone's swift and azureblob backends have no `container` key: the
        // container a profile opens has to be the path of an alias.
        let servers = vec![
            server_with(
                "blomp",
                "swift",
                "https://authenticate.blomp.com",
                443,
                Some("blomp"),
                serde_json::json!({}),
            ),
            server_with(
                "os",
                "swift",
                "https://id.example.test/v3",
                443,
                None,
                serde_json::json!({ "bucket": "media" }),
            ),
            server_with(
                "az",
                "azure",
                "acct.blob.core.windows.net",
                443,
                None,
                serde_json::json!({ "bucket": "backups" }),
            ),
            server_with(
                "os-root",
                "swift",
                "https://id.example.test/v3",
                443,
                None,
                serde_json::json!({}),
            ),
        ];
        let (_, conf) = export_to_string(&servers, "containers");
        // Blomp's one container is named after the login (`discover_container`).
        assert!(
            section_of(&conf, "blomp-alice").contains("type = alias\nremote = blomp:alice\n"),
            "{conf}"
        );
        assert!(
            section_of(&conf, "os-media").contains("remote = os:media\n"),
            "{conf}"
        );
        assert!(
            section_of(&conf, "az-backups").contains("remote = az:backups\n"),
            "{conf}"
        );
        // No container pinned, no alias: the remote lists its containers.
        assert!(!conf.contains("[os-root-"), "{conf}");

        let path = tmp_write(
            &conf,
            &format!("aeroftp-test-containers-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).expect("import");
        std::fs::remove_file(&path).ok();
        let mut names: Vec<&str> = result.servers.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            ["az", "blomp", "os", "os-root"],
            "the container aliases fold back into their profile: {names:?}"
        );
        for (name, container) in [("os", "media"), ("az", "backups"), ("blomp", "alice")] {
            let server = result.servers.iter().find(|s| s.name == name).unwrap();
            assert_eq!(
                server
                    .options
                    .as_ref()
                    .and_then(|o| o.get("bucket"))
                    .and_then(|b| b.as_str()),
                Some(container),
                "{name}: {:?}",
                server.options
            );
            // The alias path is the container itself: nothing below it to open.
            assert_eq!(server.initial_path, None, "{name}");
        }
    }

    #[test]
    fn a_foreign_alias_path_names_the_container_even_over_a_container_line() {
        // rclone ignores `container =` on swift: `os:media/photos` opens the
        // container `media`, whatever the base section says.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "[os]\ntype = swift\nauth = https://id.example.test/v3\nuser = u\nkey = k\ncontainer = other\n\n\
             [photos]\ntype = alias\nremote = os:media/photos\n",
        )
        .unwrap();
        let result = import_rclone(&path).expect("import");
        let server = result.servers.iter().find(|s| s.name == "photos").unwrap();
        assert_eq!(
            server
                .options
                .as_ref()
                .and_then(|o| o.get("bucket"))
                .and_then(|b| b.as_str()),
            Some("media")
        );
        assert_eq!(server.initial_path.as_deref(), Some("/photos"));
    }

    #[test]
    fn an_alias_over_an_oauth_remote_keeps_the_app_of_the_remote_it_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        std::fs::write(
            &path,
            "[gd]\ntype = drive\nclient_id = my-app\nclient_secret = my-secret\n\
             token = {\"access_token\":\"a\",\"refresh_token\":\"r\",\"expiry\":\"2030-01-01T00:00:00Z\"}\n\n\
             [team]\ntype = alias\nremote = gd:Team\n",
        )
        .unwrap();
        let result = import_rclone(&path).unwrap();
        let id = result_app(&result, "team");
        let secrets = result.provider_secrets.get(&id).expect("the app");
        assert_eq!(secrets.oauth_client_id.as_deref(), Some("my-app"));
        assert_eq!(secrets.oauth_client_secret.as_deref(), Some("my-secret"));
    }

    #[test]
    fn webdav_auto_scheme_matches_native_on_private_hosts() {
        for (host, port, expected) in [
            ("192.168.1.5:5005/team", 80, "http://192.168.1.5:5005/team"),
            ("192.168.1.5/team", 443, "https://192.168.1.5/team"),
            ("192.168.1.5/team", 5005, "http://192.168.1.5:5005/team"),
            ("192.168.1.5/team", 0, "https://192.168.1.5/team"),
            ("192.168.1.5/team", 80, "http://192.168.1.5/team"),
            (
                "192.168.1.5.example/team",
                5005,
                "https://192.168.1.5.example:5005/team",
            ),
        ] {
            for options in [
                serde_json::json!({}),
                serde_json::json!({"webdavScheme":"auto"}),
            ] {
                let profile = server_with("dav", "webdav", host, port, None, options);
                let native =
                    webdav_connect_url("custom-webdav", host, port, &profile.username).unwrap();
                assert_eq!(native, expected);
                let (_, conf) = export_to_string(&[profile], "private-dav");
                let sections = parse_rclone_conf(&conf);
                assert_eq!(sections["dav"]["url"], native, "{host} on {port}");
            }
        }
        let tls = server_with(
            "dav",
            "webdav",
            "192.168.1.5/team",
            5005,
            None,
            serde_json::json!({"webdavScheme":"https"}),
        );
        let (_, conf) = export_to_string(&[tls], "private-dav-tls");
        assert_eq!(
            parse_rclone_conf(&conf)["dav"]["url"],
            "https://192.168.1.5:5005/team"
        );
    }

    #[test]
    fn a_local_bridge_is_exported_on_the_scheme_its_app_serves() {
        let servers = vec![
            // Filen Desktop's WebDAV bridge: no scheme saved, AeroFTP resolves
            // it at connect; the export cannot probe and takes plain HTTP.
            server_with(
                "filen-bridge",
                "webdav",
                "local.webdav.filen.io",
                1900,
                Some("filen-desktop-webdav"),
                serde_json::json!({}),
            ),
            // A scheme saved on a bridge profile is not what AeroFTP dials
            // (it resolves the bridge at connect), so it does not decide.
            server_with(
                "filen-saved",
                "webdav",
                "local.webdav.filen.io",
                1900,
                Some("filen-desktop-webdav"),
                serde_json::json!({ "webdavScheme": "https" }),
            ),
            // Off the bridges, the saved scheme decides.
            server_with(
                "lan-http",
                "webdav",
                "nas.example.test",
                8080,
                None,
                serde_json::json!({ "webdavScheme": "http" }),
            ),
            // A LAN host on the bridge port is not a bridge.
            server_with(
                "lan",
                "webdav",
                "nas.example.test",
                1900,
                None,
                serde_json::json!({}),
            ),
        ];
        let (_, conf) = export_to_string(&servers, "bridge-scheme");
        assert!(
            section_of(&conf, "filen-bridge").contains("url = http://local.webdav.filen.io:1900\n"),
            "{conf}"
        );
        assert!(
            section_of(&conf, "filen-saved").contains("url = http://local.webdav.filen.io:1900\n"),
            "{conf}"
        );
        assert!(
            conf.contains("# 'filen-bridge': local bridge on plain HTTP"),
            "the note says where to switch to TLS:\n{conf}"
        );
        assert!(
            section_of(&conf, "lan-http").contains("url = http://nas.example.test:8080\n"),
            "{conf}"
        );
        assert!(
            section_of(&conf, "lan").contains("url = https://nas.example.test:1900\n"),
            "{conf}"
        );
    }

    #[test]
    fn an_alias_in_someone_elses_config_is_a_profile_that_opens_in_its_folder() {
        let conf = "[nas]\ntype = sftp\nhost = nas.example.test\nuser = u\n\n\
                    [team]\ntype = alias\nremote = nas:/srv/team\n\n\
                    [docs]\ntype = alias\nremote = team:docs\n\n\
                    [home]\ntype = alias\nremote = nas:projects\n\n\
                    [store]\ntype = s3\nprovider = Other\nendpoint = https://s3.example.test\naccess_key_id = a\nsecret_access_key = b\n\n\
                    [photos]\ntype = alias\nremote = store:pics/2026\n\n\
                    [local]\ntype = alias\nremote = /mnt/backup\n";
        let path = tmp_write(
            conf,
            &format!("aeroftp-test-alias-foreign-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).expect("import");
        std::fs::remove_file(&path).ok();
        let by = |n: &str| {
            result
                .servers
                .iter()
                .find(|s| s.name == n)
                .unwrap_or_else(|| panic!("{n}: {:?}", result.skipped))
        };
        assert_eq!(by("nas").initial_path, None);
        assert_eq!(by("team").initial_path.as_deref(), Some("/srv/team"));
        assert_eq!(by("team").host, "nas.example.test");
        // A chain resolves to the remote at its end.
        assert_eq!(by("docs").initial_path.as_deref(), Some("/srv/team/docs"));
        // rclone's sftp reads a relative path from the login folder.
        // AeroFTP opens a start folder without `/` from the root, so it is
        // written under the login folder in the form the provider resolves.
        assert_eq!(by("home").initial_path.as_deref(), Some("~/projects"));
        let photos = by("photos");
        assert_eq!(
            photos
                .options
                .as_ref()
                .and_then(|o| o.get("bucket"))
                .and_then(|b| b.as_str()),
            Some("pics")
        );
        assert_eq!(photos.initial_path.as_deref(), Some("/2026"));
        let local = result
            .skipped
            .iter()
            .find(|s| s.name == "local")
            .expect("local alias skipped");
        assert!(local.reason.contains("local folder"), "{}", local.reason);
        assert!(!result
            .skipped
            .iter()
            .any(|s| s.reason.contains("unsupported rclone type: alias")));
    }
    // ---- the published backend count is the code's (2026-11-06) ----

    /// The body of a top-level fn in this file, from its signature to the next
    /// top-level item.
    fn source_fn_body(signature: &str) -> &'static str {
        let src = include_str!("rclone_import.rs");
        let start = src
            .find(signature)
            .unwrap_or_else(|| panic!("no {signature}"));
        let rest = &src[start..];
        let end = rest[1..]
            .find("\nfn ")
            .into_iter()
            .chain(rest[1..].find("\npub fn "))
            .chain(rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map_or(rest.len(), |e| e + 1);
        &rest[..end]
    }

    #[test]
    fn the_backend_list_is_what_the_export_writes() {
        let body = source_fn_body("pub fn export_rclone(");
        let mut written: Vec<&str> = body
            .split("push_str(\"type = ")
            .skip(1)
            .filter_map(|rest| rest.split(|c: char| !c.is_ascii_alphanumeric()).next())
            .filter(|t| *t != "alias")
            .collect();
        written.sort_unstable();
        written.dedup();
        let mut listed: Vec<&str> = RCLONE_BRIDGE_BACKENDS
            .iter()
            .filter(|b| b.exported)
            .map(|b| b.rclone_type)
            .collect();
        listed.sort_unstable();
        assert_eq!(
            written, listed,
            "export_rclone and RCLONE_BRIDGE_BACKENDS disagree"
        );
    }

    #[test]
    fn the_backend_list_is_what_the_import_reads() {
        let body = source_fn_body("fn map_remote(");
        let match_start = body
            .find("match rclone_type.as_str()")
            .expect("the type match");
        let mut read: Vec<&str> = body[match_start..]
            .lines()
            // The type arms sit at one indentation; the first name is
            // rclone's, the others are aliases of it (`yandexdisk`).
            .filter_map(|l| l.strip_prefix("        \""))
            .filter(|l| l.contains("=>"))
            .filter_map(|l| l.split('"').next())
            // Recognized to be refused with the reason (FileLu's key).
            .filter(|t| *t != "filelu")
            .collect();
        read.sort_unstable();
        read.dedup();
        let mut listed: Vec<&str> = RCLONE_BRIDGE_BACKENDS
            .iter()
            .map(|b| b.rclone_type)
            .collect();
        listed.sort_unstable();
        assert_eq!(
            read, listed,
            "map_remote and RCLONE_BRIDGE_BACKENDS disagree"
        );
        for backend in RCLONE_BRIDGE_BACKENDS {
            let conf = format!("[x]\ntype = {}\n", backend.rclone_type);
            let remotes = parse_rclone_conf(&conf);
            if let Err(e) = map_remote("x", &remotes["x"], None, ImportSourceKind::RcloneFile) {
                assert!(
                    !e.contains("unsupported rclone type"),
                    "{}: {e}",
                    backend.rclone_type
                );
            }
        }
    }

    #[test]
    fn the_obscured_secret_keys_match_what_map_remote_reads() {
        let body = source_fn_body("fn map_remote(");
        let match_start = body
            .find("match rclone_type.as_str()")
            .expect("the type match");
        let match_end = body[match_start..]
            .find("        _ => Err(")
            .map(|rel| match_start + rel)
            .expect("wildcard arm");
        let match_body = &body[match_start..match_end];

        // Collect start line indices of each `        "..." =>` arm inside `map_remote`.
        let lines: Vec<&str> = match_body.lines().collect();
        let arm_starts: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| (l.starts_with("        \"") && l.contains("=>")).then_some(i))
            .collect();
        assert!(
            arm_starts.len() >= 20,
            "expected all backend arms in map_remote"
        );

        let mut checked_types = Vec::new();
        for (idx, &start) in arm_starts.iter().enumerate() {
            let end = arm_starts.get(idx + 1).copied().unwrap_or(lines.len());
            let arm_text = lines[start..end].join("\n");

            // Extract every string literal before `=>` on the arm header line.
            let header_pat = lines[start].split("=>").next().unwrap();
            let mut arm_names = Vec::new();
            let mut rest = header_pat;
            while let Some(q1) = rest.find('"') {
                let after = &rest[q1 + 1..];
                let Some(q2) = after.find('"') else { break };
                arm_names.push(&after[..q2]);
                rest = &after[q2 + 1..];
            }
            assert!(!arm_names.is_empty(), "empty arm header: {}", lines[start]);

            // Extract every `get_password("...")` key inside this arm's body.
            let mut read_keys: Vec<&str> = Vec::new();
            let mut scan = arm_text.as_str();
            while let Some(pos) = scan.find("get_password(\"") {
                let after = &scan[pos + "get_password(\"".len()..];
                let Some(q2) = after.find('"') else { break };
                read_keys.push(&after[..q2]);
                scan = &after[q2 + 1..];
            }
            read_keys.sort_unstable();
            read_keys.dedup();

            for arm_name in arm_names {
                checked_types.push(arm_name);
                let mut listed: Vec<&str> = obscured_secret_keys_for_type(arm_name).to_vec();
                listed.sort_unstable();
                listed.dedup();
                assert_eq!(
                    read_keys, listed,
                    "map_remote arm `{arm_name}` get_password keys disagree with obscured_secret_keys_for_type"
                );
            }
        }

        // Verify `crypt` wrapper secret keys separately since `crypt` is unwrapped
        // in `import_parsed_sections` / overlay expansion rather than `map_remote`.
        let mut crypt_listed: Vec<&str> = obscured_secret_keys_for_type("crypt").to_vec();
        crypt_listed.sort_unstable();
        assert_eq!(crypt_listed, vec!["password", "password2"]);
    }

    #[test]
    fn the_readme_and_the_cli_guide_quote_the_code_count() {
        let count = rclone_published_backends().count();
        let readme = include_str!("../../README.md");
        let row = readme
            .lines()
            .find(|l| l.starts_with("| **rclone** |"))
            .expect("README bridge row");
        assert!(
            row.contains(&format!("| {count} backend types")),
            "README says {row:?}, the code carries {count}"
        );
        let guide = include_str!("../../docs/CLI-GUIDE.md");
        let sentence = guide
            .lines()
            .find(|l| l.starts_with("Supports these rclone backend types:"))
            .expect("CLI guide backend sentence");
        let listed = sentence.split(". ").next().unwrap_or(sentence);
        // Whole entries, not substrings: `SFTP` alone must not pass for `FTP`.
        let list = listed.split_once(": ").map_or(listed, |(_, l)| l);
        let list = list.split(", plus ").next().unwrap_or(list);
        // `FTP (and FTPS)` is the entry for FTP.
        let mut entries: Vec<&str> = list
            .split(", ")
            .map(|e| e.split(" (").next().unwrap_or(e).trim())
            .collect();
        if let Some(tail) = entries.pop() {
            match tail.rsplit_once(" and ") {
                Some((before, last)) => entries.extend([before.trim(), last.trim()]),
                None => entries.push(tail),
            }
        }
        for backend in rclone_published_backends() {
            let label = backend.label.unwrap();
            assert!(
                entries.contains(&label),
                "CLI guide misses {label}: {entries:?}"
            );
        }
    }

    /// Import a config written to a temp file, removing it afterwards.
    fn import_text(conf: &str, tag: &str) -> RcloneImportResult {
        let path = tmp_write(
            conf,
            &format!("aeroftp-test-{tag}-{}.conf", std::process::id()),
        );
        let result = import_rclone(&path).expect("import");
        std::fs::remove_file(&path).ok();
        result
    }

    fn imported<'a>(result: &'a RcloneImportResult, name: &str) -> &'a ServerProfileExport {
        result
            .servers
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no profile '{name}': {:?}", result.skipped))
    }

    fn skip_reason<'a>(result: &'a RcloneImportResult, name: &str) -> &'a str {
        &result
            .skipped
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("'{name}' was not skipped"))
            .reason
    }

    fn verify_cert_of(profile: &ServerProfileExport) -> Option<bool> {
        profile
            .options
            .as_ref()
            .and_then(|o| o.get("verifyCert"))
            .and_then(|v| v.as_bool())
    }

    #[test]
    fn a_boolean_is_read_in_every_spelling_rclone_takes() {
        for spelling in ["1", "t", "T", "TRUE", "true", "True"] {
            assert_eq!(rclone_bool(spelling), Some(true), "{spelling}");
        }
        for spelling in ["0", "f", "F", "FALSE", "false", "False"] {
            assert_eq!(rclone_bool(spelling), Some(false), "{spelling}");
        }
        for spelling in ["yes", "on", "tRuE", ""] {
            assert_eq!(rclone_bool(spelling), None, "{spelling}");
        }
        let result = import_text(
            "[ftps]\ntype = ftp\nhost = h.example.test\nuser = u\nexplicit_tls = True\n\
             no_check_certificate = TRUE\n",
            "bool-spellings",
        );
        assert_eq!(verify_cert_of(imported(&result, "ftps")), Some(false));
    }

    #[test]
    fn a_bare_certificate_key_turns_checks_off_only_where_rclone_reads_it() {
        let result = import_text(
            "[dav]\ntype = webdav\nurl = https://dav.example.test/\nno_check_certificate = true\n\n\
             [dav-off]\ntype = webdav\nurl = https://dav.example.test/\n\
             override.no_check_certificate = true\n\n\
             [ftp]\ntype = ftp\nhost = h.example.test\nexplicit_tls = true\nno_check_certificate = true\n",
            "bare-cert-key",
        );
        assert_eq!(
            verify_cert_of(imported(&result, "dav")),
            None,
            "rclone verifies this remote, so the profile does too"
        );
        assert_eq!(verify_cert_of(imported(&result, "dav-off")), Some(false));
        assert_eq!(verify_cert_of(imported(&result, "ftp")), Some(false));
    }

    #[test]
    fn a_key_file_path_is_expanded_as_rclone_expands_it() {
        // Compares relative-path resolution against current_dir(): take the
        // shared env lock like every other working-directory-reading test.
        let _env = crate::test_env::lock();
        let dir = Path::new("/etc/rclone");
        let path = std::env::var("PATH").unwrap_or_default();
        assert_eq!(
            expand_rclone_path("${RCLONE_CONFIG_DIR}/id_ed25519", Some(dir)).as_deref(),
            Some("/etc/rclone/id_ed25519")
        );
        // A host PATH near the cap expands past it; the cap itself is pinned
        // by the long case below, whatever the host.
        if path.len() + 2 <= MAX_RCLONE_KEY_PATH_BYTES {
            assert_eq!(
                expand_rclone_path("$PATH/k", None),
                Some(format!("{path}/k"))
            );
            assert_eq!(
                expand_rclone_path("${PATH}-k", None),
                Some(format!("{path}-k"))
            );
        }
        assert_eq!(
            expand_rclone_path("/k/${AEROFTP_TEST_NEVER_SET_VAR}/x", None).as_deref(),
            Some("/k//x"),
            "an unset variable is empty, as in Go's os.ExpandEnv"
        );
        assert_eq!(
            expand_rclone_path("~/.ssh/id $ x", None).as_deref(),
            Some("~/.ssh/id $ x")
        );
        assert_eq!(
            expand_rclone_path("/k/${open", None).as_deref(),
            Some("/k/${open")
        );
        // A key path past PATH_MAX stops at the cap instead of allocating:
        // `${RCLONE_CONFIG_DIR}` a thousand times over a 12-byte folder.
        let long = "${RCLONE_CONFIG_DIR}".repeat(1000);
        assert_eq!(expand_rclone_path(&long, Some(dir)), None);
        // A bare file name, as the CLI passes `rclone.conf`: the folder is the
        // current one, not the empty parent that made `/id_ed25519`.
        assert_eq!(
            rclone_config_dir(Path::new("rclone.conf")),
            Some(std::env::current_dir().unwrap())
        );

        let result = import_text(
            "[key]\ntype = sftp\nhost = h.example.test\nuser = u\n\
             key_file = ${RCLONE_CONFIG_DIR}/id_ed25519\n",
            "key-file-expand",
        );
        let key = imported(&result, "key")
            .options
            .as_ref()
            .and_then(|o| o.get("private_key_path"))
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        assert_eq!(
            Path::new(&key),
            std::env::temp_dir().join("id_ed25519"),
            "the folder of the file read"
        );
    }

    #[test]
    fn an_alias_never_repeats_its_connection_string() {
        let result = import_text(
            "[mys3]\ntype = s3\nprovider = Minio\nendpoint = https://minio.example.test\n\n\
             [named]\ntype = alias\nremote = mys3,secret_access_key=ALIAS_SENTINEL_1:bucket\n\n\
             [fly]\ntype = alias\nremote = :s3,secret_access_key=ALIAS_SENTINEL_2:bucket\n\n\
             [odd]\ntype = alias\nremote = \"ALIAS_SENTINEL_3\":bucket\n",
            "alias-connection-string",
        );
        for name in ["named", "fly", "odd"] {
            let reason = skip_reason(&result, name);
            assert!(!reason.contains("SENTINEL"), "{name}: {reason}");
        }
        assert!(skip_reason(&result, "named").contains("'mys3'"));
    }

    #[test]
    fn an_aeroftp_export_does_not_fold_a_folder_into_a_rooted_drive() {
        // The fold runs before `map_alias_remote`'s guard: an alias that looks
        // generated (`gd-path`) over a Drive rooted at a folder id replaced the
        // root id with `/Team`, which opened at the account root.
        let result = import_text(
            "# Generated by AeroFTP - https://aeroftp.app\n# Exported: 2026-11-06T17:00:00Z\n\n\
             [gd]\ntype = drive\nroot_folder_id = 1AbCdEf\n\n\
             [gd-path]\ntype = alias\nremote = gd:Team\n\n\
             [plain]\ntype = drive\n\n\
             [plain-path]\ntype = alias\nremote = plain:Team\n",
            "stamped-rooted-drive",
        );
        assert_eq!(
            imported(&result, "gd").initial_path.as_deref(),
            Some("1AbCdEf")
        );
        assert!(skip_reason(&result, "gd-path").contains("root_folder_id"));
        // An unrooted Drive still folds its start folder back into the profile.
        assert!(result.servers.iter().all(|s| s.name != "plain-path"));
        assert!(imported(&result, "plain")
            .initial_path
            .as_deref()
            .is_some_and(|p| p.trim_matches('/') == "Team"));
    }

    #[test]
    fn a_remote_that_would_open_another_drive_is_refused() {
        let result = import_text(
            "[sp]\ntype = onedrive\ndrive_id = b!library\ndrive_type = documentLibrary\n\n\
             [mine]\ntype = onedrive\ndrive_id = 0123abcd\ndrive_type = personal\n\n\
             [rooted]\ntype = drive\nroot_folder_id = 1AbCdEf\n\n\
             [rooted-team]\ntype = alias\nremote = rooted:Team\n\n\
             [gd]\ntype = drive\n\n\
             [gd-team]\ntype = alias\nremote = gd:Team\n\n\
             [blank]\ntype = drive\nroot_folder_id =\n\n\
             [blank-team]\ntype = alias\nremote = blank:Team\n",
            "other-drive",
        );
        assert!(skip_reason(&result, "sp").contains("SharePoint"));
        assert!(imported(&result, "mine").options.is_some());
        assert!(skip_reason(&result, "rooted-team").contains("root_folder_id"));
        assert_eq!(
            imported(&result, "gd-team").initial_path.as_deref(),
            Some("/Team")
        );
        // A blank `root_folder_id` is the account root, not a folder id.
        assert_eq!(imported(&result, "blank").initial_path, None);
        assert_eq!(
            imported(&result, "blank-team").initial_path.as_deref(),
            Some("/Team")
        );
    }

    #[test]
    fn a_relative_sftp_folder_is_under_the_login_folder_both_ways() {
        let result = import_text(
            "[nas]\ntype = sftp\nhost = nas.example.test\nuser = u\n\n\
             [nas-projects]\ntype = alias\nremote = nas:projects\n",
            "sftp-relative-alias",
        );
        assert_eq!(
            imported(&result, "nas-projects").initial_path.as_deref(),
            Some("~/projects"),
            "AeroFTP reads a start folder without `/` from the root"
        );
        let servers = vec![
            server_with(
                "proj",
                "sftp",
                "nas.example.test",
                22,
                None,
                serde_json::json!({ "initial_path": "~/projects" }),
            ),
            server_with(
                "home",
                "sftp",
                "nas.example.test",
                22,
                None,
                serde_json::json!({ "initial_path": "~" }),
            ),
        ];
        let (_, conf) = export_to_string(&servers, "sftp-relative-export");
        assert!(
            section_of(&conf, "proj-path").contains("remote = proj:projects\n"),
            "{conf}"
        );
        assert!(!conf.contains("[home-path]"), "{conf}");
    }

    #[test]
    fn a_webdav_url_keeps_its_scheme_port_and_encoded_collection() {
        let result = import_text(
            "[dav]\ntype = webdav\nurl = http://nas.example.test:8080/dav\n",
            "webdav-scheme",
        );
        let dav = imported(&result, "dav");
        assert_eq!(
            dav.options.as_ref().and_then(|o| o.get("webdavScheme")),
            Some(&serde_json::json!("http"))
        );
        let servers = vec![server_with(
            "tls80",
            "webdav",
            "dav.example.test",
            80,
            None,
            serde_json::json!({ "webdavScheme": "https" }),
        )];
        let (_, conf) = export_to_string(&servers, "webdav-port");
        assert!(
            section_of(&conf, "tls80").contains("url = https://dav.example.test:80"),
            "{conf}"
        );
        assert_eq!(
            webdav_alias_path(
                "https://dav.example.test/team%20docs/",
                "/team docs/Photos",
                "u"
            ),
            "Photos"
        );
    }

    #[test]
    fn a_swift_export_signs_in_where_the_profile_does() {
        let servers = vec![
            server_with(
                "sw",
                "swift",
                "https://auth.example.test/v3",
                443,
                None,
                serde_json::json!({ "endpoint": "https://elsewhere.example.test/v3" }),
            ),
            server_with(
                "lead",
                "swift",
                "https://auth.example.test/v3",
                443,
                None,
                serde_json::json!({ "bucket": " media" }),
            ),
            server_with(
                "trail",
                "swift",
                "https://auth.example.test/v3",
                443,
                None,
                serde_json::json!({ "bucket": "media " }),
            ),
        ];
        let (_, conf) = export_to_string(&servers, "swift-auth-host");
        let sw = section_of(&conf, "sw");
        assert!(
            sw.contains("auth = https://auth.example.test/v3\n"),
            "{conf}"
        );
        assert!(!conf.contains("elsewhere"), "{conf}");
        assert!(conf.contains("remote = lead: media\n"), "{conf}");
        assert!(!conf.contains("remote = trail:"), "{conf}");
        assert!(conf.contains("cannot hold 'media '"), "{conf}");
    }

    #[test]
    fn a_swift_export_without_a_scheme_signs_in_at_the_endpoint_the_profile_dials() {
        // profile_connection_extra dials an http(s) endpoint when the host has
        // no scheme; the export wrote `https://<host>` and sent the password
        // to a service the profile never signs in to.
        let servers = vec![
            server_with(
                "bare",
                "swift",
                "auth.example.test",
                443,
                None,
                serde_json::json!({ "endpoint": "https://keystone.example.test/v3" }),
            ),
            server_with(
                "plain",
                "swift",
                "auth.example.test/v3",
                443,
                None,
                serde_json::json!({ "endpoint": "keystone.example.test/v3" }),
            ),
        ];
        let (_, conf) = export_to_string(&servers, "swift-bare-host");
        assert!(
            section_of(&conf, "bare").contains("auth = https://keystone.example.test/v3\n"),
            "{conf}"
        );
        // An endpoint without a scheme is not dialled: the host is.
        assert!(
            section_of(&conf, "plain").contains("auth = https://auth.example.test/v3\n"),
            "{conf}"
        );
    }

    #[test]
    fn a_space_after_the_colon_is_part_of_the_folder_rclone_opens() {
        // rclone v1.75.2 opens ` sp` for `remote = loc: sp` and drops only the
        // trailing spaces, with the rest of the value.
        let bucket_of = |result: &RcloneImportResult, name: &str| {
            imported(result, name)
                .options
                .as_ref()
                .and_then(|o| o.get("bucket"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        let servers = vec![server_with(
            "lead",
            "swift",
            "https://auth.example.test/v3",
            443,
            None,
            serde_json::json!({ "bucket": " media" }),
        )];
        let (_, conf) = export_to_string(&servers, "lead-space-out");
        let back = import_text(&conf, "lead-space-back");
        assert_eq!(
            bucket_of(&back, "lead").as_deref(),
            Some(" media"),
            "{conf}"
        );
        let foreign = import_text(
            "[s3r]\ntype = s3\nprovider = AWS\n\n\
             [pics]\ntype = alias\nremote = s3r: media/2026\n\n\
             [nas]\ntype = sftp\nhost = nas.example.test\nuser = u\n\n\
             [docs]\ntype = alias\nremote = nas: docs\n\n\
             [deep]\ntype = alias\nremote = docs: sub\n\n\
             [relcrypt]\ntype = crypt\nremote = nas: docs\n\
             password = Z5gL8_HnB9SyJT5RjJtYcEBwiBrSN8h0fHelLigK\n\n\
             [abscrypt]\ntype = crypt\nremote = nas:/docs\n\
             password = Z5gL8_HnB9SyJT5RjJtYcEBwiBrSN8h0fHelLigK\n\n\
             [homecrypt]\ntype = crypt\nremote = nas:\n\
             password = Z5gL8_HnB9SyJT5RjJtYcEBwiBrSN8h0fHelLigK\n\n\
             [rootcrypt]\ntype = crypt\nremote = nas:/\n\
             password = Z5gL8_HnB9SyJT5RjJtYcEBwiBrSN8h0fHelLigK\n",
            "lead-space-foreign",
        );
        // A crypt over SFTP opens where an alias does: under the login folder
        // for `nas: docs`, from the root for `nas:/docs`.
        assert_eq!(
            imported(&foreign, "relcrypt").initial_path.as_deref(),
            Some("~/ docs")
        );
        assert_eq!(
            imported(&foreign, "abscrypt").initial_path.as_deref(),
            Some("/docs")
        );
        // `nas:` is the login folder, never the whole remote from the root.
        assert_eq!(
            imported(&foreign, "homecrypt").initial_path.as_deref(),
            Some("~")
        );
        assert_eq!(
            imported(&foreign, "rootcrypt").initial_path.as_deref(),
            Some("/")
        );
        assert_eq!(bucket_of(&foreign, "pics").as_deref(), Some(" media"));
        assert_eq!(
            imported(&foreign, "pics").initial_path.as_deref(),
            Some("/2026")
        );
        assert_eq!(
            imported(&foreign, "docs").initial_path.as_deref(),
            Some("~/ docs")
        );
        assert_eq!(
            imported(&foreign, "deep").initial_path.as_deref(),
            Some("~/ docs/ sub"),
            "through an alias chain too"
        );
    }

    #[test]
    fn a_hand_written_alias_in_an_aeroftp_file_stays_its_own_profile() {
        let servers = vec![server_with(
            "nas",
            "sftp",
            "nas.example.test",
            22,
            None,
            serde_json::json!({ "initial_path": "/team" }),
        )];
        let (_, conf) = export_to_string(&servers, "fold-provenance");
        let conf = format!("{conf}\n[nas-backup]\ntype = alias\nremote = nas:/backup\n");
        let result = import_text(&conf, "fold-provenance-import");
        assert_eq!(
            imported(&result, "nas").initial_path.as_deref(),
            Some("/team")
        );
        assert_eq!(
            imported(&result, "nas-backup").initial_path.as_deref(),
            Some("/backup")
        );
        assert!(is_generated_alias_name("nas-path", "nas", "sftp", "/team"));
        assert!(is_generated_alias_name(
            "nas-path-2",
            "nas",
            "sftp",
            "/team"
        ));
        assert!(!is_generated_alias_name(
            "nas-backup",
            "nas",
            "sftp",
            "backup"
        ));
        assert!(is_generated_alias_name("s3-media", "s3", "s3", "media"));
        assert!(!is_generated_alias_name(
            "s3-media",
            "s3",
            "s3",
            "media/2026"
        ));
    }

    #[test]
    fn the_export_counts_profiles_apart_from_the_remotes_they_write() {
        let servers = vec![export_server(
            "minio",
            "s3",
            Some(serde_json::json!({
                "bucket": "media",
                "endpoint": "https://minio.example.test",
                "rcloneCryptEnabled": true,
                "rcloneCryptPassword": "pw",
                "rcloneCryptOverlayScope": "/media/vault",
            })),
        )];
        let (outcome, conf) = export_to_string(&servers, "count-and-bucket-scope");
        assert_eq!(outcome.profiles, 1, "{conf}");
        assert_eq!(outcome.exported, 3, "base, bucket alias and crypt:\n{conf}");
        assert_eq!(
            crate::bridge_shared::ExportReport::into_export_parts(outcome).0,
            1,
            "the GUI and the CLI report profiles"
        );
        // The scope is under the bucket the alias opens, folder `media` included.
        assert!(
            conf.contains("remote = minio-media:/media/vault\n"),
            "{conf}"
        );
    }

    #[test]
    fn lifetimecloud_rclone_export_resolves_username_for_omitted_blank_and_string_fields() {
        let omitted_host_json: RcloneExportServer = serde_json::from_value(serde_json::json!({
            "id": "lc-omitted",
            "name": "lc omitted",
            "port": 443,
            "username": "alice",
            "protocol": "webdav",
            "providerId": "lifetimecloud",
        }))
        .expect("omitted host deserializes");
        let blank_host = RcloneExportServer {
            id: "lc-blank".into(),
            name: "lc blank".into(),
            host: "   ".into(),
            port: 443,
            username: "alice".into(),
            protocol: Some("webdav".into()),
            options: None,
            provider_id: Some("lifetimecloud".into()),
        };
        let template_host = server_with(
            "lc template",
            "webdav",
            "https://lifetimecloud.me/dav/{username}/",
            443,
            Some("lifetimecloud"),
            serde_json::json!({ "basePath": "", "verifyCert": "false" }),
        );
        let expanded_host = server_with(
            "lc expanded",
            "webdav",
            "https://lifetimecloud.me/dav/alice/",
            443,
            Some("lifetimecloud"),
            serde_json::json!({}),
        );

        let servers = [omitted_host_json, blank_host, template_host, expanded_host];
        let (outcome, conf) = export_to_string(&servers, "lc-export");
        assert_eq!(outcome.exported, 4, "{conf}");
        assert!(
            !conf.contains("{username}"),
            "literal template leaked into rclone export:\n{conf}"
        );
        for remote in ["lc omitted", "lc blank", "lc template", "lc expanded"] {
            let sec = section_of(&conf, remote);
            assert!(
                sec.contains("url = https://lifetimecloud.me/dav/alice/\n"),
                "{remote}:\n{sec}"
            );
            assert!(sec.contains("vendor = other\n"), "{remote}:\n{sec}");
            assert!(sec.contains("user = alice\n"), "{remote}:\n{sec}");
        }
        assert!(
            section_of(&conf, "lc template").contains("override.no_check_certificate = true\n"),
            "{conf}"
        );
    }

    /// The start folder is checked for an edge space as filled: the alias is
    /// left out where the filled folder ends in one, and kept where only a
    /// middle segment holds the template. A user name with an edge space no
    /// longer gets this far (`a_value_rclone_would_trim_refuses_the_profile`).
    #[test]
    fn a_start_folder_alias_is_checked_for_an_edge_space_after_the_fill() {
        let lc = |name: &str, folder: &str| RcloneExportServer {
            id: format!("lc-{name}"),
            name: name.into(),
            host: "".into(),
            port: 443,
            username: "alice".into(),
            protocol: Some("webdav".into()),
            options: Some(serde_json::json!({ "initial_path": folder })),
            provider_id: Some("lifetimecloud".into()),
        };
        let servers = [
            // Filled, the folder ends in a space: rclone would read the alias
            // as another folder.
            lc("lc space", "/dav/{username}/Photos "),
            // The template only in the middle segment: the alias holds.
            lc("lc mid", "/dav/{username}/Photos"),
        ];
        let (_, conf) = export_to_string(&servers, "lc-space-export");
        assert!(
            conf.contains(
                "# start-folder alias for 'lc space' omitted: rclone's config cannot hold '/dav/alice/Photos ', whose name ends in a space"
            ),
            "{conf}"
        );
        assert!(!conf.contains("Photos \n"), "{conf}");
        assert!(!conf.contains("alias for 'lc mid' omitted"), "{conf}");
        assert!(
            conf.lines()
                .any(|l| l.starts_with("remote = ") && l.ends_with(":Photos")),
            "{conf}"
        );
    }

    /// A crypt scope is checked for an edge space as filled, like the start
    /// folder above. Trimmed, `/dav/{username}/vault ` wrapped `/vault/alice`,
    /// another folder, where none of the encrypted files are.
    #[test]
    fn a_crypt_scope_is_checked_for_an_edge_space_after_the_fill() {
        let lc = |name: &str, scope: &str| RcloneExportServer {
            id: format!("lc-{name}"),
            name: name.into(),
            host: "".into(),
            port: 443,
            username: "alice".into(),
            protocol: Some("webdav".into()),
            options: Some(serde_json::json!({
                "rcloneCryptEnabled": true,
                "rcloneCryptPassword": "pw",
                "rcloneCryptOverlayScope": scope,
            })),
            provider_id: Some("lifetimecloud".into()),
        };
        let servers = [
            lc("lc space", "/dav/{username}/vault "),
            lc("lc plain", "/dav/{username}/vault"),
        ];
        let (outcome, conf) = export_to_string(&servers, "lc-crypt-space-export");
        let refused: Vec<(&str, &str)> = outcome
            .skipped
            .iter()
            .map(|skip| (skip.name.as_str(), skip.reason.as_str()))
            .collect();
        assert_eq!(refused.len(), 1, "{refused:?}\n{conf}");
        assert_eq!(refused[0].0, "lc space", "{conf}");
        assert!(
            refused[0].1.ends_with(
                ":/vault ', whose name ends in a space, which rclone's config cannot hold"
            ),
            "{refused:?}"
        );
        assert!(!conf.contains("lc space:/vault\n"), "{conf}");
        let (notes, _) = notes_and_body(&conf, "lc space");
        assert!(
            notes
                .join("\n")
                .contains("# crypt overlay for 'lc space' not written"),
            "{conf}"
        );
        // The same template without the space wraps its folder.
        assert_eq!(crypt_remotes(&conf), ["lc plain:/vault"], "{conf}");
    }

    /// The start folder and the crypt scope are written as the profile opens
    /// them for every protocol, not only WebDAV: an sftp or ftp alias written
    /// from the stored path reached rclone as `nas:/home/{username}/backup`,
    /// and the transfer created that literal folder. A template the user name
    /// cannot fill refuses the profile with the reason, whatever the protocol.
    #[test]
    fn every_protocol_exports_the_start_folder_and_crypt_scope_as_the_profile_opens_them() {
        let profile = |name: &str, proto: &str, user: &str, options: serde_json::Value| {
            let mut server = export_server(name, proto, Some(options));
            server.username = user.into();
            server
        };
        let folder = serde_json::json!({ "initial_path": "/home/{username}/backup" });
        let servers = [
            profile("nas", "sftp", "alice", folder.clone()),
            profile("pub", "ftp", "alice", folder.clone()),
            profile("sec", "ftps", "alice", folder.clone()),
            profile(
                "box",
                "sftp",
                "alice",
                serde_json::json!({
                    "rcloneCryptEnabled": true,
                    "rcloneCryptPassword": "pw",
                    "rcloneCryptOverlayScope": "/srv/{username}/vault",
                }),
            ),
        ];
        let (outcome, conf) = export_to_string(&servers, "folders-filled");
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert!(!conf.contains("{username}"), "{conf}");
        let aliases: Vec<&str> = conf
            .lines()
            .collect::<Vec<_>>()
            .windows(2)
            .filter(|pair| pair[0] == "type = alias")
            .filter_map(|pair| pair[1].strip_prefix("remote = "))
            .collect();
        assert_eq!(
            aliases,
            [
                "nas:/home/alice/backup",
                "pub:home/alice/backup",
                "sec:home/alice/backup"
            ],
            "{conf}"
        );
        assert_eq!(crypt_remotes(&conf), ["box:/srv/alice/vault"], "{conf}");

        // Unfillable, the profile is refused with the reason: no user name,
        // or one that cannot sit in a folder path.
        let servers = [
            profile("none", "sftp", "", folder.clone()),
            profile("slash", "ftp", "a/b", folder.clone()),
        ];
        let (outcome, conf) = export_to_string(&servers, "folders-unfillable");
        assert_eq!(outcome.exported, 0, "{conf}");
        let reasons: Vec<(&str, &str)> = outcome
            .skipped
            .iter()
            .map(|skip| (skip.name.as_str(), skip.reason.as_str()))
            .collect();
        assert_eq!(
            reasons[0],
            (
                "none",
                crate::connection_manifest::USERNAME_TEMPLATE_MISSING
            )
        );
        assert_eq!(reasons[1].0, "slash");
        assert!(
            reasons[1].1.contains("cannot be used in a folder path"),
            "{reasons:?}"
        );
        // Only the reasons name the placeholder: no written value holds it.
        assert!(
            conf.lines()
                .all(|l| l.starts_with('#') || !l.contains("{username}")),
            "{conf}"
        );
    }

    /// rclone reads a config value without the spaces at its ends, so a
    /// value that names the account, the server or the credential and starts
    /// or ends in one would come back as another: `user = alice ` was read as
    /// `alice`, the same URL with another login. The profile is refused with
    /// the field. A password written in obscured form keeps its spaces.
    #[test]
    fn a_value_rclone_would_trim_refuses_the_profile() {
        let refusal = |servers: &[RcloneExportServer], passwords: &[(&str, &str)]| {
            let (outcome, conf) = export_with_passwords(servers, passwords, "edge-space");
            assert_eq!(outcome.exported, 0, "{conf}");
            outcome
                .skipped
                .iter()
                .map(|skip| skip.reason.clone())
                .collect::<Vec<_>>()
        };
        for proto in ["webdav", "sftp"] {
            for user in [" alice", "alice "] {
                let mut server = server_with(
                    "edge",
                    proto,
                    "https://dav.example.test/dav/",
                    443,
                    None,
                    serde_json::json!({}),
                );
                if proto == "sftp" {
                    server.host = "nas.example".into();
                }
                server.username = user.into();
                assert_eq!(
                    refusal(&[server], &[]),
                    ["its user name starts or ends in a space, which rclone's config cannot hold: rclone would read it back without the space"],
                    "{proto} {user:?}"
                );
            }
        }
        let s3 = |options: serde_json::Value| server_with("edge", "s3", "", 443, None, options);
        // A profile, the passwords of its export, and the field it is refused for.
        type Row<'a> = (RcloneExportServer, &'a [(&'a str, &'a str)], &'a str);
        let rows: [Row; 5] = [
            (
                server_with(
                    "edge",
                    "swift",
                    "https://auth.example.test/v3",
                    443,
                    None,
                    serde_json::json!({ "tenant": "team " }),
                ),
                &[],
                "tenant",
            ),
            (
                s3(serde_json::json!({ "bucket": "media", "region": " eu-1" })),
                &[],
                "region",
            ),
            (
                s3(
                    serde_json::json!({ "bucket": "media", "endpoint": "https://s3.example.test " }),
                ),
                &[],
                "endpoint",
            ),
            (
                s3(serde_json::json!({ "bucket": "media" })),
                &[("edge", "secret ")],
                "secret",
            ),
            (
                server_with(
                    "edge",
                    "sftp",
                    "nas.example ",
                    22,
                    None,
                    serde_json::json!({}),
                ),
                &[],
                "host",
            ),
        ];
        for (server, passwords, what) in rows {
            let reasons = refusal(&[server], passwords);
            assert_eq!(reasons.len(), 1, "{what}: {reasons:?}");
            assert!(
                reasons[0].starts_with(&format!("its {what} starts or ends")),
                "{what}: {reasons:?}"
            );
        }

        // A backend that does not write the user name is not refused for it.
        let mut label = server_with(
            "label",
            "pcloud",
            "api.pcloud.com",
            443,
            None,
            serde_json::json!({}),
        );
        label.username = "alice@example.test ".into();
        let (outcome, conf) = export_to_string(&[label], "edge-space-label");
        assert!(
            outcome
                .skipped
                .iter()
                .all(|skip| !skip.reason.contains("user name")),
            "{:?}\n{conf}",
            outcome.skipped
        );

        // Exported and read back: the same user, and an obscured password
        // with its spaces.
        let server = server_with(
            "plain",
            "sftp",
            "nas.example",
            22,
            None,
            serde_json::json!({}),
        );
        let (outcome, conf) =
            export_with_passwords(&[server], &[("plain", " pw ")], "edge-space-plain");
        assert_eq!(outcome.exported, 1, "{conf}");
        let sections = parse_rclone_conf(&conf);
        let remote = &sections["plain"];
        assert_eq!(remote.get("user").map(String::as_str), Some("alice"));
        let pass = remote.get("pass").expect("pass written");
        assert_eq!(reveal_canonical_rclone(pass).unwrap(), " pw ");
    }

    /// A value of only spaces is read back by rclone as empty. Where the
    /// connect uses it as written (a password a backend writes in clear, a
    /// login), the export would open another account, and the profile is
    /// refused. A password written in obscured form keeps its bytes, and a
    /// value the connect treats as absent when blank (a region) is exported.
    #[test]
    fn a_value_of_only_spaces_is_refused_where_the_connect_uses_it_as_written() {
        let only_spaces = |what: &str| {
            format!(
                "its {what} is only spaces, which rclone's config cannot hold: rclone would read it back empty"
            )
        };
        let swift = server_with(
            "swift",
            "swift",
            "https://auth.example.test/v3",
            443,
            None,
            serde_json::json!({ "tenant": "team" }),
        );
        let s3 = server_with(
            "s3",
            "s3",
            "",
            443,
            None,
            serde_json::json!({ "bucket": "media" }),
        );
        for (server, name) in [(swift, "swift"), (s3, "s3")] {
            let (outcome, conf) =
                export_with_passwords(&[server], &[(name, "   ")], "only-spaces-secret");
            assert_eq!(outcome.exported, 0, "{name}: {conf}");
            let reasons: Vec<&str> = outcome.skipped.iter().map(|s| s.reason.as_str()).collect();
            assert_eq!(reasons, [only_spaces("secret")], "{name}");
        }
        let mut login = server_with(
            "login",
            "sftp",
            "nas.example",
            22,
            None,
            serde_json::json!({}),
        );
        login.username = "   ".into();
        let (outcome, conf) = export_to_string(&[login], "only-spaces-login");
        assert_eq!(outcome.exported, 0, "{conf}");
        assert_eq!(outcome.skipped[0].reason, only_spaces("user name"));

        // Obscured, the password keeps its bytes.
        let obscured = server_with(
            "obscured",
            "sftp",
            "nas.example",
            22,
            None,
            serde_json::json!({}),
        );
        let (outcome, conf) =
            export_with_passwords(&[obscured], &[("obscured", "   ")], "only-spaces-obscured");
        assert_eq!(outcome.exported, 1, "{conf}");
        let sections = parse_rclone_conf(&conf);
        let pass = sections["obscured"].get("pass").expect("pass written");
        assert_eq!(reveal_canonical_rclone(pass).unwrap(), "   ");

        // A blank region is no region for the connect and for rclone alike.
        let region = server_with(
            "region",
            "s3",
            "",
            443,
            None,
            serde_json::json!({ "bucket": "media", "region": "   " }),
        );
        let (outcome, conf) =
            export_with_passwords(&[region], &[("region", "secret")], "only-spaces-region");
        assert!(outcome.skipped.is_empty(), "{:?}\n{conf}", outcome.skipped);
        assert!(conf.contains("\n[region]\ntype = s3\n"), "{conf}");
    }

    /// Every value the export may write keeps its edge spaces or refuses the
    /// profile, for every protocol the rclone gate lets through, so a backend
    /// added later cannot write a trimmed twin unnoticed. Driven only by the
    /// gate (`bridge_supported_protocols`) and by the option keys the export's
    /// own code reads, never by the refusal's lists: the user name, the host,
    /// the secret and each option in turn carry a unique token with a space on
    /// one side. Either the profile is refused, or no `key = value` line has a
    /// value that starts or ends in a space, and the token never appears
    /// without the space it was given.
    #[test]
    fn no_exported_value_is_a_trimmed_twin_of_the_profile_value() {
        let code_of = |src: &str| {
            src.split("#[cfg(test)]\nmod tests")
                .next()
                .unwrap()
                .to_string()
        };
        let code = [
            code_of(include_str!("rclone_import.rs")),
            code_of(include_str!("bridge_shared.rs")),
            code_of(include_str!("profile_loader.rs")),
        ]
        .concat();
        let mut keys: Vec<String> = code
            .match_indices("get(\"")
            .filter_map(|(at, _)| {
                let rest = &code[at + 5..];
                let end = rest.find('"')?;
                let key = &rest[..end];
                key.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    .then(|| key.to_string())
            })
            .collect();
        keys.sort();
        keys.dedup();
        assert!(
            keys.iter().any(|k| k == "region") && keys.len() > 20,
            "{keys:?}"
        );

        const TOKEN: &str = "edgevalue7";
        // The bucket or container each backend's own connect opens for the
        // profile, computed by its config builder: the export must name that
        // one. A backend whose connect does not read it (Swift discovers its
        // container) keeps the value as given.
        let connect_bucket = |proto: &str, given: &str| -> Option<String> {
            use crate::providers::ProviderType;
            let config = |provider_type, key: &str| crate::providers::ProviderConfig {
                name: "remote".into(),
                provider_type,
                host: "host.example".into(),
                port: Some(443),
                username: Some("user".into()),
                password: Some("pw".into()),
                initial_path: None,
                extra: [(key.to_string(), given.to_string())].into_iter().collect(),
            };
            match proto {
                "s3" => crate::providers::types::S3Config::from_provider_config(&config(
                    ProviderType::S3,
                    "bucket",
                ))
                .ok()
                .map(|c| c.bucket),
                "azure" => crate::providers::types::AzureConfig::from_provider_config(&config(
                    ProviderType::Azure,
                    "container",
                ))
                .ok()
                .map(|c| c.container),
                "backblaze" => crate::providers::b2::B2Config::from_provider_config(&config(
                    ProviderType::Backblaze,
                    "bucket",
                ))
                .ok()
                .map(|c| c.bucket),
                // The form keeps the workspace in `bucket`.
                "dosya" => crate::providers::dosya::DosyaConfig::from_provider_config(&config(
                    ProviderType::Dosya,
                    "bucket",
                ))
                .ok()
                .and_then(|c| c.workspace_id),
                _ => None,
            }
        };
        let base_options = |proto: &str| -> serde_json::Value {
            match proto {
                "proton" => serde_json::json!({
                    "proton_mode": "native",
                    PROTON_SESSION_OPTION: r#"{"uid":"u","access_token":"a","refresh_token":"r","key_password":"k"}"#,
                }),
                "zohoworkdrive" => {
                    serde_json::json!({ "region": "us", "root_folder_id": "abc123" })
                }
                "cloudinary" => serde_json::json!({ "bucket": "demo-cloud" }),
                "imagekit" => serde_json::json!({ "imagekit_public_key": "public_x" }),
                "kdrive" => serde_json::json!({ "drive_id": "12345" }),
                "s3" => serde_json::json!({ "bucket": "media" }),
                _ => serde_json::json!({}),
            }
        };
        let mut checked = 0;
        let mut twins: Vec<String> = Vec::new();
        for proto in crate::bridge_shared::bridge_supported_protocols("rclone") {
            let mut fields: Vec<String> = vec!["user name".into(), "host".into(), "secret".into()];
            fields.extend(keys.iter().map(|k| format!("option {k}")));
            for field in &fields {
                for given in [format!(" {TOKEN}"), format!("{TOKEN} ")] {
                    let mut server = export_server("remote", proto, Some(base_options(proto)));
                    if *proto == "webdav" {
                        server.host = "https://dav.example.test/dav/".into();
                    }
                    let mut password = "pw".to_string();
                    match field.as_str() {
                        "user name" => server.username = given.clone(),
                        "host" => server.host = given.clone(),
                        "secret" => password = given.clone(),
                        option => {
                            let key = option.trim_start_matches("option ");
                            server.options.as_mut().unwrap()[key] =
                                serde_json::Value::String(given.clone());
                        }
                    }
                    let (outcome, conf) = export_with_passwords(
                        &[server],
                        &[("remote", password.as_str())],
                        "trim-twin",
                    );
                    checked += 1;
                    if outcome.exported == 0 {
                        continue;
                    }
                    for line in conf.lines().filter(|l| !l.starts_with('#')) {
                        let Some((_, value)) = line.split_once(" = ") else {
                            continue;
                        };
                        if value.trim() != value {
                            twins.push(format!("{proto} {field} {given:?}: `{line}` keeps an edge space rclone drops"));
                        } else if value.contains(TOKEN) {
                            let expected = (field == "option bucket")
                                .then(|| connect_bucket(proto, &given))
                                .flatten()
                                .unwrap_or_else(|| given.clone());
                            if !value.contains(expected.as_str())
                                || (expected != given && value.contains(given.as_str()))
                            {
                                twins.push(format!(
                                    "{proto} {field} {given:?}: `{line}` is not what the profile opens ({expected:?})"
                                ));
                            }
                        }
                    }
                }
            }
        }
        twins.dedup();
        assert!(twins.is_empty(), "{}", twins.join("\n"));
        assert!(checked > 100, "{checked}");
    }

    #[test]
    fn template_messy_config_parity_between_parse_rclone_conf_and_span_parser() {
        let messy = "\
# leading comment
; semicolon comment
orphan_key = orphan_value
malformed line without equals
[first]
type = sftp
host = one.example.test
user = alice

# repeated header overrides/merges keys identically
[first]
host = two.example.test

[   ]
still_first = yes

[second]
type=webdav
url = https://dav.example.test/files
bad syntax here
user = bob
";
        let legacy = parse_rclone_conf(messy);
        let spanned = parse_ini_sections_with_spans(messy);
        let from_spans: HashMap<String, RcloneRemote> = spanned
            .sections
            .iter()
            .map(|s| (s.name.clone(), s.data.clone()))
            .collect();
        assert_eq!(legacy, from_spans);
        assert_eq!(legacy.len(), 2);
        assert_eq!(
            legacy["first"].get("host").map(String::as_str),
            Some("two.example.test")
        );
        assert_eq!(
            legacy["first"].get("still_first").map(String::as_str),
            Some("yes")
        );
    }

    #[test]
    fn template_span_parser_flags_duplicate_headers_orphan_keys_and_malformed_lines_with_exact_line_numbers(
    ) {
        let input = "\
orphan = value
bad syntax
[alpha]
type = ftp
host = ftp.example.test
[alpha]
user = alice
[unclosed
not_an_assignment
";
        let res = parse_ini_sections_with_spans(input);
        assert!(res
            .issues
            .iter()
            .any(|i| i.line == 1 && i.block_name.is_none()));
        assert!(res
            .issues
            .iter()
            .any(|i| i.line == 2 && i.block_name.is_none()));
        assert!(res
            .issues
            .iter()
            .any(|i| i.line == 6 && i.block_name.as_deref() == Some("alpha")));
        assert!(res
            .issues
            .iter()
            .any(|i| i.line == 8 && i.block_name.as_deref() == Some("alpha")));
        assert!(res
            .issues
            .iter()
            .any(|i| i.line == 9 && i.block_name.as_deref() == Some("alpha")));
    }

    #[test]
    fn a_long_block_name_with_many_bad_lines_keeps_bounded_diagnostics() {
        // One huge header followed by thousands of unparsable lines: every bad
        // line used to clone the whole block name into its own diagnostic.
        let name = "n".repeat(8192);
        let bad_lines = 5000;
        let mut input = format!("[{name}]\ntype = ftp\n");
        for _ in 0..bad_lines {
            input.push_str("x\n");
        }
        input.push_str(&format!("[{name}]\n"));

        let res = parse_ini_sections_with_spans(&input);
        assert_eq!(res.sections.len(), 1);
        assert_eq!(res.issues.len(), MAX_PARSE_ISSUES + 1);
        let retained: usize = res
            .issues
            .iter()
            .map(|i| i.message.len() + i.block_name.as_ref().map_or(0, String::len))
            .sum();
        assert!(retained < 64 * 1024, "diagnostics retain {retained} bytes");
        for issue in &res.issues[..MAX_PARSE_ISSUES] {
            let quoted = issue.block_name.as_deref().unwrap();
            assert_eq!(
                quoted,
                format!("{}...", &name[..MAX_ISSUE_BLOCK_NAME_CHARS])
            );
        }
        let summary = res.issues.last().unwrap();
        let dropped = bad_lines + 1 - MAX_PARSE_ISSUES;
        assert_eq!(summary.line, 3 + MAX_PARSE_ISSUES);
        assert_eq!(summary.block_name, None);
        assert_eq!(
            summary.message,
            format!(
                "{dropped} more syntax issues from line {} on are not listed.",
                3 + MAX_PARSE_ISSUES
            )
        );
    }

    #[test]
    fn a_duplicate_long_header_is_quoted_cut_and_a_short_one_whole() {
        let name = "d".repeat(4096);
        let res = parse_ini_sections_with_spans(&format!("[{name}]\n[{name}]\n[ab]\n[ab]\n"));
        assert_eq!(res.issues.len(), 2);
        let cut = format!("{}...", &name[..MAX_ISSUE_BLOCK_NAME_CHARS]);
        assert_eq!(res.issues[0].block_name.as_deref(), Some(cut.as_str()));
        assert_eq!(
            res.issues[0].message,
            format!(
                "Duplicate block header '[{cut}]' on line 2; keys merge into the earlier block."
            )
        );
        assert_eq!(res.issues[1].block_name.as_deref(), Some("ab"));
        assert_eq!(
            res.issues[1].message,
            "Duplicate block header '[ab]' on line 4; keys merge into the earlier block."
        );
        // a multibyte name is cut on a character boundary
        let wide = "é".repeat(MAX_ISSUE_BLOCK_NAME_CHARS + 5);
        assert_eq!(
            issue_block_name(&wide),
            format!("{}...", "é".repeat(MAX_ISSUE_BLOCK_NAME_CHARS))
        );
    }

    #[test]
    fn template_secret_policy_requires_explicit_choice_never_guesses_and_preserves_23char_plain() {
        // 23 ASCII characters valid as unpadded URL-safe base64 whose AES-256-CTR
        // decryption may happen to pass a lenient UTF-8 check, guessing would
        // silently mangle it instead of keeping it byte-for-byte.
        let plain_23 = "QuJDREVGR0hJSktMTU5PUFE";
        assert_eq!(plain_23.len(), 23);

        let cfg = format!(
            "\
[alpha]
type = sftp
host = sftp.example.test
user = alice
pass = {plain_23}

[beta]
type = ftp
host = ftp.example.test
user = bob
pass = AnotherPlain456!
"
        );
        let default_res =
            evaluate_template_text(&cfg, None, "test-paste", &TemplateSecretPolicy::default())
                .unwrap();
        assert_eq!(default_res.servers.len(), 2);
        assert!(default_res.servers.iter().all(|s| s.credential.is_none()));
        assert!(default_res.secret_blocks["alpha"].chosen_form.is_none());
        assert!(default_res.secret_blocks["beta"].chosen_form.is_none());

        let mut per_block = HashMap::new();
        per_block.insert("alpha".to_string(), TemplateSecretForm::Clear);
        let scoped_res = evaluate_template_text(
            &cfg,
            None,
            "test-paste",
            &TemplateSecretPolicy {
                default_form: None,
                per_block,
            },
        )
        .unwrap();
        let alpha = scoped_res
            .servers
            .iter()
            .find(|s| s.name == "alpha")
            .unwrap();
        let beta = scoped_res
            .servers
            .iter()
            .find(|s| s.name == "beta")
            .unwrap();
        assert_eq!(alpha.credential.as_deref(), Some(plain_23));
        assert!(beta.credential.is_none());

        let global_res = evaluate_template_text(
            &cfg,
            None,
            "test-paste",
            &TemplateSecretPolicy {
                default_form: Some(TemplateSecretForm::Clear),
                per_block: HashMap::new(),
            },
        )
        .unwrap();
        let beta_global = global_res
            .servers
            .iter()
            .find(|s| s.name == "beta")
            .unwrap();
        assert_eq!(beta_global.credential.as_deref(), Some("AnotherPlain456!"));
    }

    #[test]
    fn template_webdav_url_userinfo_strips_schemes_and_keeps_password_verbatim() {
        // Case 1: URL password only -> stored verbatim without demanding a secret-form choice,
        // even when another secret field on another form or no secret choice is present.
        let cfg = "\
[dav]
type = webdav
url = https://alice:secret%2B1@dav.example.test/dav/
";
        let unchosen =
            evaluate_template_text(cfg, None, "test-paste", &TemplateSecretPolicy::default())
                .unwrap();
        assert!(
            unchosen.secret_blocks.is_empty(),
            "URL password must not request a secret-form choice"
        );
        let srv = &unchosen.servers[0];
        assert_eq!(srv.host, "dav.example.test");
        assert!(!srv.host.contains('@') && !srv.host.contains("secret"));
        assert_eq!(srv.username, "alice");
        assert_eq!(srv.credential.as_deref(), Some("secret+1"));
        assert_eq!(
            srv.options
                .as_ref()
                .and_then(|o| o.get("basePath"))
                .and_then(|v| v.as_str()),
            Some("/dav/")
        );

        // Case 2: URL password alongside key_file_pass keeps URL password byte-for-byte regardless of Obscured choice.
        let obsc_kfp = obscure_password("kfp-secret").unwrap();
        let cfg_with_kfp = format!(
            "[dav-kfp]\ntype = webdav\nurl = https://alice:UrlPass!@dav.example.test/dav/\nkey_file_pass = {obsc_kfp}\n"
        );
        let with_obscured = evaluate_template_text(
            &cfg_with_kfp,
            None,
            "test-paste",
            &TemplateSecretPolicy {
                default_form: Some(TemplateSecretForm::Obscured),
                per_block: HashMap::new(),
            },
        )
        .unwrap();
        assert_eq!(
            with_obscured.servers[0].credential.as_deref(),
            Some("UrlPass!")
        );

        // Case 3: Explicit pass wins over URL password, URL password is never stored or echoed.
        let cfg_explicit = "\
[dav-explicit]
type = webdav
url = https://alice:UrlShadowSecret@dav.example.test/dav/
pass = ExplicitSecret
";
        let explicit_unchosen = evaluate_template_text(
            cfg_explicit,
            None,
            "test-paste",
            &TemplateSecretPolicy::default(),
        )
        .unwrap();
        assert!(explicit_unchosen.servers[0].credential.is_none());

        let explicit_clear = evaluate_template_text(
            cfg_explicit,
            None,
            "test-paste",
            &TemplateSecretPolicy {
                default_form: Some(TemplateSecretForm::Clear),
                per_block: HashMap::new(),
            },
        )
        .unwrap();
        assert_eq!(
            explicit_clear.servers[0].credential.as_deref(),
            Some("ExplicitSecret")
        );

        // Uppercase / WebDAV / DAV / scheme-relative / leading-tab userinfo never leaks into host or basePath.
        for (label, raw_url, expected_host, expected_base, expected_scheme) in [
            (
                "upper-https",
                "HTTPS://alice:U%401@dav.example.test/dav/",
                "dav.example.test",
                Some("/dav/"),
                Some("https"),
            ),
            (
                "webdav",
                "webdav://bob:P1@dav.example.test:8080/files/",
                "dav.example.test",
                Some("/files/"),
                Some("http"),
            ),
            (
                "davs",
                "davs://carol:P2@dav.example.test/sub",
                "dav.example.test",
                Some("/sub"),
                Some("https"),
            ),
            (
                "scheme-rel",
                "//dave:P3@dav.example.test/rel/",
                "dav.example.test",
                Some("/rel/"),
                None,
            ),
            (
                "tab-bare",
                "\teve:P4@dav.example.test/bare/",
                "dav.example.test",
                Some("/bare/"),
                None,
            ),
        ] {
            let b1_cfg = format!("[{label}]\ntype = webdav\nurl = {raw_url}\n");
            let eval = evaluate_template_text(
                &b1_cfg,
                None,
                "test-paste",
                &TemplateSecretPolicy::default(),
            )
            .unwrap();
            let s = &eval.servers[0];
            assert_eq!(s.host, expected_host, "{label}");
            assert!(!s.host.contains('@'), "{label}: {}", s.host);
            assert_eq!(
                s.options
                    .as_ref()
                    .and_then(|o| o.get("basePath"))
                    .and_then(|v| v.as_str()),
                expected_base,
                "{label}"
            );
            assert_eq!(
                s.options
                    .as_ref()
                    .and_then(|o| o.get("webdavScheme"))
                    .and_then(|v| v.as_str()),
                expected_scheme,
                "{label}"
            );
        }
        assert!(host_field_carries_userinfo("//bob:pw@sftp.example.test"));
        assert!(host_field_carries_userinfo(
            "\tHTTPS://bob:pw@sftp.example.test/x"
        ));
        assert!(!host_field_carries_userinfo(
            "https://s3.example.test/@public"
        ));
    }

    #[test]
    fn template_webdav_url_password_follows_crypt_wrapper_and_drops_on_merged_duplicate_header() {
        let obsc_crypt_pw = obscure_password("vault-pw").unwrap();
        let cfg_crypt = format!(
            "[dav]\ntype = webdav\nurl = https://alice:CryptWrapPass@dav.example.test/dav/\n\
             [vault]\ntype = crypt\nremote = dav:enc\npassword = {obsc_crypt_pw}\n"
        );
        let crypt_eval = evaluate_template_text(
            &cfg_crypt,
            None,
            "test-paste",
            &TemplateSecretPolicy {
                default_form: Some(TemplateSecretForm::Obscured),
                per_block: HashMap::new(),
            },
        )
        .unwrap();
        let dav_srv = crypt_eval
            .servers
            .iter()
            .find(|s| s.name == "dav")
            .expect("dav server present");
        let vault_srv = crypt_eval
            .servers
            .iter()
            .find(|s| s.name == "vault")
            .expect("vault crypt server present");
        assert_eq!(dav_srv.credential.as_deref(), Some("CryptWrapPass"));
        assert_eq!(vault_srv.credential.as_deref(), Some("CryptWrapPass"));

        let cfg_dup = "\
[dup-url]
type = webdav
url = https://alice:FirstSecret@first.example/dav/
[dup-url]
url = https://second.example/dav/
";
        let dup_eval = evaluate_template_text(
            cfg_dup,
            None,
            "test-paste",
            &TemplateSecretPolicy::default(),
        )
        .unwrap();
        assert_eq!(dup_eval.servers.len(), 1);
        assert_eq!(dup_eval.servers[0].name, "dup-url");
        assert_eq!(dup_eval.servers[0].host, "second.example");
        assert!(
            dup_eval.servers[0].credential.is_none(),
            "merged duplicate header whose later url omits userinfo must not inherit earlier url password"
        );
    }

    #[test]
    fn template_diagnostics_never_mention_rclone_and_preserve_block_names() {
        let cfg = "\
[bad-type]
type = not_a_real_backend
[rclone-prod]
type = sftp
host = sftp.example.test
user = alice
pass = PlainTextNotObscured
socks_proxy = localhost:9005
[bad-crypt]
type = crypt
remote = missing-rclone-target:/vault
password = PlainCryptNotObscured
";
        let res = evaluate_template_text(
            cfg,
            None,
            "test-paste",
            &TemplateSecretPolicy {
                default_form: Some(TemplateSecretForm::Obscured),
                per_block: HashMap::new(),
            },
        )
        .unwrap();
        assert!(
            res.skipped
                .iter()
                .any(|s| s.name == "bad-crypt" && s.reason.contains("missing-rclone-target")),
            "{:?}",
            res.skipped
        );
        assert!(
            res.servers.iter().any(|s| s.name == "rclone-prod"),
            "block name containing rclone must stay intact"
        );
        for s in &res.skipped {
            if s.name == "bad-type" {
                assert!(
                    !s.reason.to_lowercase().contains("rclone"),
                    "skipped reason leaked word: {}",
                    s.reason
                );
            }
        }
        for w in &res.warnings {
            assert!(
                !w.reason.to_lowercase().contains("rclone"),
                "warning leaked word: {}",
                w.reason
            );
        }
        assert!(res.warnings.iter().any(|w| {
            w.name == "rclone-prod"
                && w.reason
                    .contains("configuration template uses a SOCKS5 proxy")
        }));
        for i in &res.parse_issues {
            assert!(
                !i.message.to_lowercase().contains("rclone"),
                "parse issue leaked word: {}",
                i.message
            );
        }
    }

    #[test]
    fn template_rejects_oversized_pasted_text_past_10mb_cap() {
        let big = "a".repeat(crate::bridge_shared::MAX_IMPORT_FILE_BYTES as usize + 1);
        let err =
            evaluate_template_text(&big, None, "test-paste", &TemplateSecretPolicy::default())
                .err()
                .expect("must reject template > 10 MB");
        assert!(!err.to_lowercase().contains("rclone"), "{err}");
    }

    #[test]
    fn webdav_imported_with_url_path_and_saved_base_path_connects_to_that_path() {
        let pass = obscure_password("ltc-secret").unwrap();
        let cfg = format!(
            "[ltc]\ntype = webdav\nurl = https://lifetimecloud.me/dav/alice/\nuser = alice\npass = {pass}\n"
        );
        let res = import_text(&cfg, "ltc-url-path");
        let srv = &res.servers[0];
        let val = serde_json::json!({
            "host": srv.host,
            "options": srv.options,
        });
        let (extra, resolved_host) = crate::profile_loader::profile_connection_extra(
            &val,
            crate::providers::ProviderType::WebDav,
            &srv.host,
        );
        let pcfg = crate::providers::ProviderConfig {
            name: srv.name.clone(),
            provider_type: crate::providers::ProviderType::WebDav,
            host: resolved_host,
            port: Some(srv.port as u16),
            username: Some(srv.username.clone()),
            password: srv.credential.clone(),
            initial_path: srv.initial_path.clone(),
            extra,
        };
        let webdav_cfg = crate::providers::WebDavConfig::from_provider_config(&pcfg).unwrap();
        assert_eq!(webdav_cfg.url, "https://lifetimecloud.me/dav/alice/");
    }

    #[test]
    fn webdav_export_import_connect_url_roundtrip_is_identical() {
        let original = RcloneExportServer {
            id: "srv_ltc".to_string(),
            name: "ltc".to_string(),
            host: "lifetimecloud.me".to_string(),
            port: 443,
            username: "alice".to_string(),
            protocol: Some("webdav".to_string()),
            provider_id: Some("webdav".to_string()),
            options: Some(serde_json::json!({ "basePath": "/dav/alice/" })),
        };
        let orig_val = serde_json::json!({
            "host": original.host,
            "options": original.options,
        });
        let (orig_extra, orig_host) = crate::profile_loader::profile_connection_extra(
            &orig_val,
            crate::providers::ProviderType::WebDav,
            &original.host,
        );
        let orig_url = crate::providers::WebDavConfig::from_provider_config(
            &crate::providers::ProviderConfig {
                name: original.name.clone(),
                provider_type: crate::providers::ProviderType::WebDav,
                host: orig_host,
                port: Some(original.port as u16),
                username: Some(original.username.clone()),
                password: Some("ltc-secret".to_string()),
                initial_path: None,
                extra: orig_extra,
            },
        )
        .unwrap()
        .url;

        let (_, exported) = export_to_string(&[original], "ltc-roundtrip");
        assert!(
            exported.contains("url = https://lifetimecloud.me/dav/alice/"),
            "{exported}"
        );

        let reimported = &import_text(&exported, "ltc-roundtrip-in").servers[0];
        let re_val = serde_json::json!({
            "host": reimported.host,
            "options": reimported.options,
        });
        let (re_extra, re_host) = crate::profile_loader::profile_connection_extra(
            &re_val,
            crate::providers::ProviderType::WebDav,
            &reimported.host,
        );
        let re_url = crate::providers::WebDavConfig::from_provider_config(
            &crate::providers::ProviderConfig {
                name: reimported.name.clone(),
                provider_type: crate::providers::ProviderType::WebDav,
                host: re_host,
                port: Some(reimported.port as u16),
                username: Some(reimported.username.clone()),
                password: reimported.credential.clone(),
                initial_path: reimported.initial_path.clone(),
                extra: re_extra,
            },
        )
        .unwrap()
        .url;
        assert_eq!(orig_url, "https://lifetimecloud.me/dav/alice/");
        assert_eq!(re_url, orig_url);
    }

    #[test]
    fn parse_ini_sections_handles_malformed_headers_and_slices_without_panicking() {
        let big = format!("[{}]\ntype = ftp\n", "a".repeat(16 * 1024));
        let fuzz_cases: Vec<String> = vec![
            "[".to_string(),
            "]".to_string(),
            "[]".to_string(),
            "[ ]".to_string(),
            "[a".to_string(),
            "a]".to_string(),
            "[[a]]".to_string(),
            "[a]b".to_string(),
            "[\u{00e9}".to_string(),
            "[\0a]".to_string(),
            "\u{FEFF}[valid_bom]\ntype = ftp\nhost = h.example\n".to_string(),
            "[crlf]\r\ntype = ftp\r\nhost = h.example\r\n".to_string(),
            big,
            "[\0\u{00e9}\nkey\0 = val\0\n".to_string(),
        ];
        for sample in &fuzz_cases {
            let parsed = parse_ini_sections_with_spans(sample);
            let _legacy = parse_rclone_conf(sample);
            let _ = parsed.issues.len();
        }
        assert_eq!(parse_ini_sections_with_spans("[").issues.len(), 1);
        assert_eq!(
            parse_ini_sections_with_spans("\u{FEFF}[bom]\ntype = ftp\n").sections[0].name,
            "bom"
        );
        let crlf = parse_ini_sections_with_spans("[crlf]\r\ntype = ftp\r\nhost = a\r\n");
        assert_eq!(crlf.sections[0].name, "crlf");
        assert_eq!(
            crlf.sections[0].data.get("host").map(String::as_str),
            Some("a")
        );
    }

    #[test]
    fn cloudinary_api_key_is_never_treated_as_obscured_secret_unlike_filen_api_key() {
        // Cloudinary's `api_key` is a plain account username; even when it has
        // canonical 22-char base64url length it must neither trigger
        // secret-form prompting nor be stripped on default or Clear evaluation.
        let canonical_22 = obscure_password("").unwrap();
        let cfg = format!(
            "[cl]\ntype = cloudinary\ncloud_name = demo-cloud\napi_key = {canonical_22}\napi_secret = plain-secret\n"
        );
        for policy in [
            TemplateSecretPolicy::default(),
            TemplateSecretPolicy {
                default_form: Some(TemplateSecretForm::Clear),
                ..Default::default()
            },
        ] {
            let out = evaluate_template_text(&cfg, None, "cl-test", &policy).unwrap();
            assert!(
                !out.secret_blocks.contains_key("cl"),
                "cloudinary must not enter secret_blocks: {:?}",
                out.secret_blocks
            );
            assert_eq!(out.servers.len(), 1, "{:?}", out.skipped);
            assert_eq!(out.servers[0].username, canonical_22);
        }

        // Contrast with Filen: `api_key` IS an obscured-capable secret field.
        let filen_key = obscure_password("filen-cli-secret").unwrap();
        let filen_cfg =
            format!("[fil]\ntype = filen\nemail = user@example.test\napi_key = {filen_key}\n");
        let filen_out = evaluate_template_text(
            &filen_cfg,
            None,
            "fil-test",
            &TemplateSecretPolicy::default(),
        )
        .unwrap();
        assert!(
            filen_out.secret_blocks.contains_key("fil"),
            "filen api_key must still require secret form selection"
        );
        assert!(filen_out.secret_blocks["fil"].looks_obscured);
    }

    #[test]
    fn url_query_and_fragment_secrets_never_reach_saved_profiles() {
        let secret = "RCLONE_QUERY_SENTINEL";
        let config = format!(
            "[s3-query]\ntype = s3\nprovider = Other\nendpoint = https://objects.example.test:9000/base?token={secret}#fragment\naccess_key_id = DEMOKEY\nsecret_access_key = demosecret\n\n\
             [swift-query]\ntype = swift\nauth = https://swift.example.test/v3?token={secret}#fragment\nuser = alice\nkey = demosecret\n\n\
             [pcloud-query]\ntype = pcloud\nhostname = https://api.pcloud.com?token={secret}#fragment\n\n\
             [koofr-query]\ntype = koofr\nendpoint = https://app.koofr.net?token={secret}#fragment\nuser = alice\n\n\
             [imagekit-query]\ntype = imagekit\nendpoint = https://ik.imagekit.io/demo?token={secret}#fragment\nprivate_key = demosecret\n\n\
             [ftp-query]\ntype = ftp\nhost = ftp.example.test?token={secret}#fragment\nuser = alice\n"
        );
        let result = import_text(&config, "query-secret-endpoints");
        assert_eq!(result.servers.len(), 6, "{:?}", result.skipped);
        let server = |name: &str| {
            result
                .servers
                .iter()
                .find(|server| server.name == name)
                .unwrap()
        };
        assert_eq!(server("s3-query").host, "objects.example.test");
        assert_eq!(server("s3-query").port, 9000);
        assert_eq!(
            server("s3-query")
                .options
                .as_ref()
                .and_then(|options| options.get("endpoint")),
            Some(&serde_json::json!("https://objects.example.test:9000/base"))
        );
        assert_eq!(server("swift-query").host, "https://swift.example.test/v3");
        assert_eq!(server("pcloud-query").host, "api.pcloud.com");
        assert_eq!(server("koofr-query").host, "app.koofr.net");
        assert_eq!(
            server("imagekit-query").username,
            "https://ik.imagekit.io/demo"
        );
        assert_eq!(server("ftp-query").host, "ftp.example.test");
        let serialized =
            serde_json::to_string(&(&result.servers, &result.skipped, &result.warnings)).unwrap();
        assert!(!serialized.contains(secret), "{serialized}");
    }

    #[test]
    fn url_userinfo_is_rejected_and_never_leaks_into_diagnostics_or_json() {
        let cfg = "\
[cl-info]
type = cloudinary
cloud_name = demo
api_key = 123
api_secret = sec
upload_prefix = https://user:TopSecret99@api-eu.cloudinary.com

[cl-query]
type = cloudinary
cloud_name = demo
api_key = 123
api_secret = sec
upload_prefix = https://api-eu.cloudinary.com?token=TopSecret99#frag

[s3-info]
type = s3
endpoint = https://u:TopSecret99@s3.example.test

[ik-info]
type = imagekit
endpoint = https://u:TopSecret99@ik.imagekit.io/demo

[kf-info]
type = koofr
endpoint = https://u:TopSecret99@app.koofr.net

[pc-info]
type = pcloud
hostname = https://u:TopSecret99@api.pcloud.com

[sw-info]
type = swift
auth = https://u:TopSecret99@swift.example.test/v3
user = alice
key = pw

[ftp-info]
type = ftp
host = ftp://u:TopSecret99@ftp.example.test

[sftp-info]
type = sftp
host = sftp://u:TopSecret99@sftp.example.test
";
        let out = evaluate_template_text(cfg, None, "leak-test", &TemplateSecretPolicy::default())
            .unwrap();
        let out_clear = evaluate_template_text(
            cfg,
            None,
            "leak-test-clear",
            &TemplateSecretPolicy {
                default_form: Some(TemplateSecretForm::Clear),
                ..Default::default()
            },
        )
        .unwrap();
        for run in [&out, &out_clear] {
            assert!(
                run.servers.is_empty(),
                "none of the blocks with tainted endpoints may import: {}",
                run.servers.len()
            );
            assert_eq!(run.skipped.len(), 9);
            let serialized = serde_json::json!({
                "skipped": &run.skipped,
                "warnings": &run.warnings,
                "parseIssues": &run.parse_issues,
            })
            .to_string();
            assert!(
                !serialized.contains("TopSecret99"),
                "secret leaked in diagnostics/JSON:\n{serialized}"
            );
        }

        for default_secret_form in [None, Some(TemplateSecretForm::Clear)] {
            let preview = crate::template_import::preview_template_with_current(
                &crate::template_import::TemplateInput::Text {
                    content: cfg.to_string(),
                },
                &crate::template_import::TemplatePreviewOptions {
                    default_secret_form,
                    ..Default::default()
                },
                &[],
            )
            .unwrap();
            let preview_json = serde_json::to_string(&preview).unwrap();
            assert!(
                !preview_json.contains("TopSecret99"),
                "secret leaked in serialized preview report:\n{preview_json}"
            );
        }
    }

    #[test]
    fn percent_decode_userinfo_lossless_handles_large_invalid_pct_run_in_linear_time() {
        assert_eq!(
            percent_decode_userinfo_lossless("%C3%A9%FF%FF%E2%82%AC%80abc%ff"),
            "é%FF%FF€%80abc%ff"
        );
        let huge = "%FF".repeat(200_000);
        let url = format!("https://alice:{huge}@dav.example.test/files");
        let decoded = percent_decode_userinfo_lossless(&huge);
        let parts = parse_webdav_url_parts(&url);
        assert_eq!(decoded.len(), huge.len());
        assert_eq!(parts.userinfo_user.as_deref(), Some("alice"));
        assert_eq!(parts.userinfo_pass.as_deref(), Some(huge.as_str()));
        let run = |n: usize| "%FF".repeat(n);
        crate::linear_time::assert_linear(
            "a %FF run",
            200_000,
            run,
            percent_decode_userinfo_lossless,
        );
        crate::linear_time::assert_linear(
            "a %FF run through parse_webdav_url_parts",
            200_000,
            |n| format!("https://alice:{}@dav.example.test/files", run(n)),
            parse_webdav_url_parts,
        );
    }

    #[test]
    fn webdav_alias_and_crypt_do_not_duplicate_base_path_on_build_url() {
        let pass = obscure_password("ltc-secret").unwrap();
        let crypt_pw = obscure_password("vault-pass").unwrap();
        let cfg = format!(
            "[ltc]\ntype = webdav\nurl = https://lifetimecloud.me/dav/alice/\nuser = alice\npass = {pass}\n\n\
             [ltc-docs]\ntype = alias\nremote = ltc:docs\n\n\
             [ltc-crypt]\ntype = crypt\nremote = ltc-docs:vault\npassword = {crypt_pw}\n"
        );
        let res = import_text(&cfg, "ltc-alias-crypt");
        for (name, expected_initial, expected_path_suffix) in [
            ("ltc-docs", Some("/docs"), "/dav/alice/docs"),
            ("ltc-crypt", Some("/docs/vault"), "/dav/alice/docs/vault"),
        ] {
            let srv = res
                .servers
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("missing server {name}"));
            assert_eq!(
                srv.initial_path.as_deref(),
                expected_initial,
                "{name} initial_path must not duplicate basePath: {:?}",
                srv.initial_path
            );
            let val = serde_json::json!({ "host": srv.host, "options": srv.options });
            let (extra, resolved_host) = crate::profile_loader::profile_connection_extra(
                &val,
                crate::providers::ProviderType::WebDav,
                &srv.host,
            );
            let webdav_cfg = crate::providers::WebDavConfig::from_provider_config(
                &crate::providers::ProviderConfig {
                    name: srv.name.clone(),
                    provider_type: crate::providers::ProviderType::WebDav,
                    host: resolved_host,
                    port: Some(srv.port as u16),
                    username: Some(srv.username.clone()),
                    password: srv.credential.clone(),
                    initial_path: srv.initial_path.clone(),
                    extra,
                },
            )
            .unwrap();
            let composed = format!(
                "{}{}",
                webdav_cfg.url.trim_end_matches('/'),
                webdav_cfg.initial_path.as_deref().unwrap_or("")
            );
            assert_eq!(
                composed,
                format!("https://lifetimecloud.me{expected_path_suffix}"),
                "composed URL for {name} doubled basePath: {composed}"
            );
        }
    }

    /// A key path under the file's folder is joined with the platform's own
    /// separator, component by component; any other variable keeps the
    /// textual expansion.
    #[test]
    fn a_key_path_under_the_config_folder_is_joined_onto_it() {
        let dir = Path::new("/srv/templates");
        assert_eq!(
            join_under_config_dir("$RCLONE_CONFIG_DIR/keys/id_ed25519", Some(dir)),
            Some(
                dir.join("keys")
                    .join("id_ed25519")
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert_eq!(
            join_under_config_dir("${RCLONE_CONFIG_DIR}/id_ed25519", Some(dir)),
            Some(dir.join("id_ed25519").to_string_lossy().into_owned())
        );
        assert_eq!(
            join_under_config_dir("$RCLONE_CONFIG_DIRX/id", Some(dir)),
            None
        );
        assert_eq!(
            join_under_config_dir("$RCLONE_CONFIG_DIR/$USER/id", Some(dir)),
            None
        );
        assert_eq!(join_under_config_dir("$RCLONE_CONFIG_DIR/id", None), None);
    }

    /// On Unix a backslash is part of a key file's name, never a separator.
    #[cfg(unix)]
    #[test]
    fn a_backslash_stays_in_a_unix_key_file_name() {
        let dir = Path::new("/srv/templates");
        assert_eq!(
            join_under_config_dir("$RCLONE_CONFIG_DIR/deploy\\key.pem", Some(dir)),
            Some("/srv/templates/deploy\\key.pem".to_string())
        );
        // A backslash right after the folder variable is not a separator either:
        // the textual expansion keeps it.
        assert_eq!(
            join_under_config_dir("$RCLONE_CONFIG_DIR\\key.pem", Some(dir)),
            None
        );
    }

    #[test]
    fn orphan_key_value_diagnostic_does_not_leak_url_password_in_preview() {
        let orphan_tpl = "\
https://alice:OrphanSecret99@example.test/dav?q=1
[ok]
type = webdav
url = https://dav.example.test/files
";
        let parsed = parse_ini_sections_with_spans(orphan_tpl);
        assert!(
            parsed
                .issues
                .iter()
                .any(|i| i.line == 1 && i.block_name.is_none()),
            "orphan line outside [name] must emit a parse issue: {:?}",
            parsed.issues
        );
        let preview = crate::template_import::preview_template_with_current(
            &crate::template_import::TemplateInput::Text {
                content: orphan_tpl.to_string(),
            },
            &crate::template_import::TemplatePreviewOptions::default(),
            &[],
        )
        .unwrap();
        let preview_json = serde_json::to_string(&preview).unwrap();
        assert!(
            !preview_json.contains("OrphanSecret99"),
            "orphan diagnostic leaked URL password in serialized preview:\n{preview_json}"
        );
    }

    #[test]
    fn wasabi_export_writes_the_endpoint_region_and_keeps_custom_host_region() {
        let server = |name: &str, region: &str, endpoint: &str| RcloneExportServer {
            id: name.to_string(),
            name: name.to_string(),
            host: String::new(),
            port: 443,
            username: "AK".into(),
            protocol: Some("s3".into()),
            options: Some(serde_json::json!({
                "region": region,
                "endpoint": endpoint,
            })),
            provider_id: Some("wasabi".into()),
        };
        let servers = [
            server("eu", "us-east-1", "https://s3.eu-central-1.wasabisys.com"),
            server(
                "custom",
                "us-west-1",
                "https://s3.custom-proxy.example.test",
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rclone.conf");
        let outcome = export_rclone(&servers, &HashMap::new(), &path).unwrap();
        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(outcome.exported, 2);
        let conf = std::fs::read_to_string(&path).unwrap();

        let eu = section_of(&conf, "eu");
        assert_eq!(eu.matches("region = ").count(), 1, "{eu}");
        assert!(eu.contains("region = eu-central-1\n"), "{eu}");
        assert!(!eu.contains("us-east-1"), "{eu}");
        assert!(
            eu.contains("endpoint = https://s3.eu-central-1.wasabisys.com\n"),
            "{eu}"
        );

        let custom = section_of(&conf, "custom");
        assert_eq!(custom.matches("region = ").count(), 1, "{custom}");
        assert!(custom.contains("region = us-west-1\n"), "{custom}");
        assert!(
            custom.contains("endpoint = https://s3.custom-proxy.example.test\n"),
            "{custom}"
        );
    }
}
