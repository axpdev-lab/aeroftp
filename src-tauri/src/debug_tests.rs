// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Diagnostic test runner for the in-app DebugPanel.
//!
//! Each Tauri command implements one self-contained probe. They all return
//! the same `TestResult` shape so the frontend can render them uniformly.
//! Operations that touch a remote server (provider_selftest) live inside a
//! dedicated `aeroftp-self-test/` namespace and clean up after themselves.

use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::sync::OnceLock;
use std::time::Instant;

use crate::authorization_redaction;
use crate::credential_store::CredentialStore;
use crate::AppState;

#[derive(Serialize, Clone)]
pub struct TestResult {
    pub status: String, // "pass" | "fail" | "warn" | "skipped"
    pub duration_ms: u64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

impl TestResult {
    fn elapsed(t0: Instant) -> u64 {
        t0.elapsed().as_millis() as u64
    }

    fn pass(t0: Instant, msg: impl Into<String>) -> Self {
        Self {
            status: "pass".into(),
            duration_ms: Self::elapsed(t0),
            message: msg.into(),
            details: None,
        }
    }

    fn warn(t0: Instant, msg: impl Into<String>) -> Self {
        Self {
            status: "warn".into(),
            duration_ms: Self::elapsed(t0),
            message: msg.into(),
            details: None,
        }
    }

    fn fail(t0: Instant, msg: impl Into<String>) -> Self {
        Self {
            status: "fail".into(),
            duration_ms: Self::elapsed(t0),
            message: msg.into(),
            details: None,
        }
    }

    fn skipped(t0: Instant, msg: impl Into<String>) -> Self {
        Self {
            status: "skipped".into(),
            duration_ms: Self::elapsed(t0),
            message: msg.into(),
            details: None,
        }
    }

    #[allow(dead_code)]
    fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }
}

// ─── T1: active connection probe (FTP NOOP) ────────────────────────────────

#[tauri::command]
pub async fn debug_test_connectivity(
    state: tauri::State<'_, AppState>,
) -> Result<TestResult, String> {
    let t0 = Instant::now();
    let mut ftp = state.ftp_manager.lock().await;
    if !ftp.is_connected() {
        return Ok(TestResult::skipped(
            t0,
            "No active FTP/SFTP session to probe",
        ));
    }
    match ftp.noop().await {
        Ok(_) => Ok(TestResult::pass(t0, "Active session is healthy (NOOP OK)")),
        Err(e) => Ok(TestResult::fail(t0, format!("NOOP failed: {}", e))),
    }
}

// ─── T2: vault round-trip ──────────────────────────────────────────────────

#[tauri::command]
pub async fn debug_test_vault_roundtrip() -> Result<TestResult, String> {
    let t0 = Instant::now();
    let store = match CredentialStore::from_cache() {
        Some(s) => s,
        None => {
            return Ok(TestResult::skipped(
                t0,
                "Vault locked: unlock to run this test",
            ))
        }
    };

    let key = format!("__aeroftp_debug_test_roundtrip_{}__", uuid::Uuid::new_v4());
    let value = "round_trip_test_value_OK";

    if let Err(e) = store.store(&key, value) {
        return Ok(TestResult::fail(t0, format!("Write failed: {}", e)));
    }

    let read_value = match store.get(&key) {
        Ok(v) => v,
        Err(e) => {
            let _ = store.delete(&key);
            return Ok(TestResult::fail(t0, format!("Read failed: {}", e)));
        }
    };

    let _ = store.delete(&key);

    if read_value == value {
        Ok(TestResult::pass(t0, "Vault write/read/delete cycle OK"))
    } else {
        Ok(TestResult::fail(
            t0,
            "Read value did not match written value",
        ))
    }
}

// ─── T3: known_hosts read ──────────────────────────────────────────────────

#[tauri::command]
pub async fn debug_test_known_hosts() -> Result<TestResult, String> {
    let t0 = Instant::now();
    let path = match dirs::home_dir().map(|d| d.join(".ssh").join("known_hosts")) {
        Some(p) => p,
        None => return Ok(TestResult::warn(t0, "No home directory detected")),
    };

    if !path.exists() {
        return Ok(TestResult::skipped(
            t0,
            "~/.ssh/known_hosts not present (no SFTP hosts trusted yet)",
        ));
    }

    let content = match tokio::fs::read_to_string(&path).await {
        Ok(c) => c,
        Err(e) => {
            return Ok(TestResult::fail(
                t0,
                format!("Cannot read known_hosts: {}", e),
            ))
        }
    };

    let entries = content
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#')
        })
        .count();

    Ok(TestResult::pass(
        t0,
        format!("known_hosts readable, {} entries", entries),
    ))
}

// ─── T4: AeroVault v2 round-trip (in-memory tempdir) ───────────────────────

#[tauri::command]
pub async fn debug_test_aerovault_roundtrip() -> Result<TestResult, String> {
    let t0 = Instant::now();

    let tmp = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => {
            return Ok(TestResult::fail(
                t0,
                format!("Cannot create tempdir: {}", e),
            ))
        }
    };
    let vault_path = tmp.path().join("debug-roundtrip.aerovault");
    let vault_str = vault_path.to_string_lossy().to_string();
    let password = "debug-roundtrip-temp-password-2026".to_string();

    let opts = aerovault::CreateOptions::new(&vault_str, password.clone())
        .with_mode(aerovault::EncryptionMode::Standard);
    if let Err(e) = aerovault::Vault::create(opts) {
        return Ok(TestResult::fail(t0, format!("Vault create failed: {}", e)));
    }

    let vault = match aerovault::Vault::open(&vault_str, &password) {
        Ok(v) => v,
        Err(e) => return Ok(TestResult::fail(t0, format!("Vault reopen failed: {}", e))),
    };

    let entries = match vault.list() {
        Ok(e) => e.len(),
        Err(e) => return Ok(TestResult::fail(t0, format!("Vault list failed: {}", e))),
    };
    drop(vault);
    drop(tmp); // RAII cleanup

    Ok(TestResult::pass(
        t0,
        format!(
            "AeroVault create + reopen + list OK ({} entries on fresh vault)",
            entries
        ),
    ))
}

// ─── T5: plugin integrity walk ─────────────────────────────────────────────

#[tauri::command]
pub async fn debug_test_plugin_integrity(app: tauri::AppHandle) -> Result<TestResult, String> {
    let t0 = Instant::now();
    let plugins = match crate::plugins::list_plugins(app).await {
        Ok(p) => p,
        Err(e) => {
            return Ok(TestResult::fail(
                t0,
                format!("Cannot enumerate plugins: {}", e),
            ))
        }
    };

    if plugins.is_empty() {
        return Ok(TestResult::skipped(
            t0,
            "No plugins installed (nothing to verify)",
        ));
    }

    Ok(TestResult::pass(
        t0,
        format!(
            "Plugin manifest walk OK: {} plugin(s) enumerated",
            plugins.len()
        ),
    ))
}

// ─── Bundle export (Pass 5) ────────────────────────────────────────────────
//
// Mirror of the frontend `redactSensitive` patterns (src/utils/redactSensitive.ts)
// so the `AeroFTP.log` tail we pull off disk before zipping is sanitized in the
// same way as the live buffer. The frontend-supplied buffers (logs, network)
// arrive already redacted; we re-apply here only to the on-disk raw log. Both
// tables run src/shared/redaction-cases.json, so a rule changed on one side
// only turns the other side's test red.

/// What a rule puts where it matches.
#[derive(Clone, Copy)]
enum Replacement {
    /// A credential: the match, its kept label (`$1`) left out, becomes the
    /// text (`$1` expanded).
    Text(&'static str),
    /// The same for an identity rule (an address, a home folder, a hash):
    /// see [`redact`].
    Identity(&'static str),
    /// The e-mail rule, an identity rule whose spans know their `@` (U1).
    Email(&'static str),
    /// The userinfo of a URL, masked by [`redact_url_userinfo`].
    UrlUserinfo,
    /// The values of the signed-URL parameters, in the text and in every
    /// decoded view of it ([`signed_query_spans`]).
    SignedQuery,
    /// Every IPv4 address except the loopback and unspecified ones, which the
    /// log keeps for local debugging. The `regex` crate has no look-around, so
    /// the exception is decided on the match, not in the pattern.
    Ipv4,
}

/// Names of the fields whose value is a secret, in JSON and in key=value form,
/// written in snake_case, kebab-case or camelCase (`access_token`, `api-key`,
/// `clientSecret`). A name may follow snake or kebab words (`session_token`,
/// `prod_db_admin_user_password`) but not an open prefix: `nextToken`, `tokens`
/// and `bypass` stay. The prefix is bounded on purpose, 8 segments of at most 24
/// characters: `-` is not a word character, so an unbounded prefix would start a
/// match after every hyphen and cost a quadratic scan on a long kebab run (the
/// class of the email rule below). The rules are case-insensitive; the frontend
/// twin writes the same text.
macro_rules! secret_name {
    () => {
        r"(?:(?:[A-Za-z0-9]{1,24}[_-]){0,8}(?:password|passwd|passphrase|pwd|secret(?:[_-]?(?:access[_-]?)?key)?|api[_-]?key|access[_-]?key|(?:access|auth|refresh|id)[_-]?token|token|private[_-]?key|(?:client|totp|consumer)[_-]?secret|account[_-]?key|shared[_-]?access[_-]?(?:key|signature))|pass)"
    };
}

/// The value after a key: the marker (a redacted line stays as it is), a string
/// whose quotes are escaped (`\"v\"`, from a Debug or JSON dump of the line), a
/// quoted string that ends at its closing quote (an escaped quote does not end
/// it; a line cut inside the value has no closing quote and ends there), or a
/// bare word up to the next delimiter.
macro_rules! secret_value {
    () => {
        concat!(
            r#"(?:\*\*\*REDACTED\*\*\*|\\""#,
            authorization_redaction::escaped_body!(),
            r#"(?:\\")?|"(?:[^"\\]|\\.)*"?|'(?:[^'\\]|\\.)*'?|[^\s,;'"<>]+)"#
        )
    };
}

const REDACTION_RULES: &[(&str, Replacement)] = &[
    // Inline credentials in URLs: a linear scan, not a pattern (see
    // `redact_url_userinfo`); the pattern only names the rule. Read on the
    // original text like every rule (T3).
    (r"://", Replacement::UrlUserinfo),
    // Authorization first, ahead of every key and Bearer rule below, so
    // `Authorization: Bearer sk-...` is one marker. Shared with
    // `ai::sanitize_error_message`.
    (
        authorization_redaction::IN_JSON_STRING,
        Replacement::Text("$1***REDACTED***"),
    ),
    (
        authorization_redaction::QUOTED,
        Replacement::Text("$1\"***REDACTED***\""),
    ),
    (
        authorization_redaction::credentials!(r"\*\*\*REDACTED\*\*\*"),
        Replacement::Text("authorization: ***REDACTED***"),
    ),
    (
        r"sk-(ant|proj|live|test)-[A-Za-z0-9_\-]{16,}",
        Replacement::Text("sk-***REDACTED***"),
    ),
    // Only `sk` needs the word boundary: `task-...` is not a key.
    (
        r"(\bsk|nvapi|xai)-[A-Za-z0-9_-]{20,}",
        Replacement::Text("$1-***REDACTED***"),
    ),
    (
        r"nt_live_[A-Za-z0-9_-]{20,}",
        Replacement::Text("nt_live_***REDACTED***"),
    ),
    (
        r"sk_(live|test)_[A-Za-z0-9]{16,}",
        Replacement::Text("sk_***REDACTED***"),
    ),
    (
        r"\bBearer\s+[A-Za-z0-9_\-.~+/]{8,}=*",
        Replacement::Text("Bearer ***REDACTED***"),
    ),
    (
        concat!(r"(?i)\bx-api-key\s*[:=]\s*", secret_value!()),
        Replacement::Text("x-api-key: ***REDACTED***"),
    ),
    (
        r"\beyJ[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}\.[A-Za-z0-9_-]{6,}",
        Replacement::Text("***JWT-REDACTED***"),
    ),
    // Serialized secret fields in JSON: "password":"..." -> "password":"***REDACTED***".
    // The value ends at its closing quote; an escaped quote inside it does not end it.
    (
        concat!(
            r#"(?i)(""#,
            secret_name!(),
            r#""\s*:\s*)"(?:[^"\\]|\\.)*"?"#
        ),
        Replacement::Text("$1\"***REDACTED***\""),
    ),
    // The same inside a JSON string, where each quote is escaped: the value ends
    // at the first lone `\"`, and an inner `\\\"` belongs to it.
    (
        concat!(
            r#"(?i)(\\""#,
            secret_name!(),
            r#"\\"[ \t]*:[ \t]*\\")"#,
            authorization_redaction::escaped_body!()
        ),
        Replacement::Text("$1***REDACTED***"),
    ),
    // MCP-06: generic key=value secrets (password=, secret:, token=, ...).
    // Keeps the key and its separator for debugging context, scrubs the value.
    (
        concat!(r"(?i)(\b", secret_name!(), r"\s*[:=]\s*)", secret_value!(),),
        Replacement::Text("$1***REDACTED***"),
    ),
    (
        r"[A-Za-z0-9._%+-]{1,64}@[A-Za-z0-9.-]+\.[A-Za-z]{2,}",
        Replacement::Email("***@***"),
    ),
    // The signature of a signed URL (an S3 presigned URL, an Azure SAS, a
    // CloudFront or Google signed URL): whoever holds it holds the access.
    // `key` and `sig` go only as a query parameter (after `?`, `&`, or the
    // `;` of `&amp;` in an XML body), so an object key named in the error
    // text stays. The frontend twin writes the same two rules.
    (
        r#"(?i)\b(X-Amz-(?:Signature|Credential|Security-Token)|signature)=[^&\s"'<>]+"#,
        Replacement::Text("$1=***REDACTED***"),
    ),
    (
        r#"(?i)([?&;](?:key|sig))=[^&\s"'<>]+"#,
        Replacement::Text("$1=***REDACTED***"),
    ),
    // The same values where the text hides the parameter from the two
    // patterns above: inside a JSON string the `&` before `sig=` can be
    // written `\u0026`, so every decoded view is scanned too; the pattern
    // only names the rule (`signed_query_spans`).
    (r"=", Replacement::SignedQuery),
    (r"\b(?:\d{1,3}\.){3}\d{1,3}\b", Replacement::Ipv4),
    (r"/home/[A-Za-z0-9._-]+", Replacement::Identity("/home/***")),
    (
        r"/Users/[A-Za-z0-9._-]+",
        Replacement::Identity("/Users/***"),
    ),
    (
        // Greedy to the next backslash, as on main, so a name with a space
        // is masked whole; a credential it runs into is only partly
        // covered, so the span is kept and joins the union (U1). A line
        // break ends it.
        r"(?i)C:\\Users\\[^\\\r\n]+",
        Replacement::Identity("C:\\Users\\***"),
    ),
    (
        r"\b[A-Fa-f0-9]{32,}\b",
        Replacement::Identity("***HEX-REDACTED***"),
    ),
];

/// A rule that does not compile would drop out of the policy without a word
/// (IPv4 did, for a look-around the `regex` crate rejects), so it stops the
/// first redaction instead; `every_redaction_rule_compiles` runs it in CI.
fn redaction_patterns() -> &'static [(regex::Regex, Replacement)] {
    static PATTERNS: OnceLock<Vec<(regex::Regex, Replacement)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        REDACTION_RULES
            .iter()
            .map(|(pattern, replacement)| {
                let re = regex::Regex::new(pattern)
                    .unwrap_or_else(|e| panic!("redaction rule {pattern:?} does not compile: {e}"));
                (re, *replacement)
            })
            .collect()
    })
}

/// In valid JSON, the index of the quote that ends the string token whose
/// content starts at `from` (a backslash escapes the next byte), and whether
/// the token holds an escape.
fn scan_string_token(bytes: &[u8], from: usize) -> (usize, bool) {
    let mut k = from;
    let mut escaped = false;
    while k < bytes.len() {
        match bytes[k] {
            b'\\' => {
                escaped = true;
                k += 2;
            }
            b'"' => return (k, escaped),
            _ => k += 1,
        }
    }
    (bytes.len(), escaped)
}

/// The content of the valid JSON string token `[from, end)`, decoded, and
/// for each decoded byte the index of the raw character or escape it comes
/// from (one more entry: `end`). A lone surrogate escape decodes to U+FFFD:
/// `serde_json` refuses it into a `String` where `JSON.parse` keeps it, and
/// either way it is one character that is no delimiter, so the decision is
/// the TS twin's (a shared case pins it).
fn decode_string_token(text: &str, from: usize, end: usize) -> (String, Vec<usize>) {
    let bytes = text.as_bytes();
    let hex = |at: usize| u32::from_str_radix(&text[at..at + 4], 16).unwrap_or(0xFFFD);
    let mut decoded = String::with_capacity(end - from);
    let mut raw = Vec::with_capacity(end - from + 1);
    let mut k = from;
    while k < end {
        let start = k;
        let ch = if bytes[k] != b'\\' {
            let ch = text[k..].chars().next().unwrap_or('\u{FFFD}');
            k += ch.len_utf8();
            ch
        } else {
            let escape = bytes[k + 1];
            k += 2;
            match escape {
                b'b' => '\u{8}',
                b'f' => '\u{c}',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let unit = hex(k);
                    k += 4;
                    let low = (bytes.get(k) == Some(&b'\\') && bytes.get(k + 1) == Some(&b'u'))
                        .then(|| hex(k + 2))
                        .filter(|low| {
                            (0xD800..0xDC00).contains(&unit) && (0xDC00..0xE000).contains(low)
                        });
                    match low {
                        Some(low) => {
                            k += 6;
                            char::from_u32(0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00))
                                .unwrap_or('\u{FFFD}')
                        }
                        None => char::from_u32(unit).unwrap_or('\u{FFFD}'),
                    }
                }
                other => other as char,
            }
        };
        raw.extend(std::iter::repeat_n(start, ch.len_utf8()));
        decoded.push(ch);
    }
    raw.push(end);
    (decoded, raw)
}

/// Text that is not JSON as a whole, read as ONE string body (X2): the
/// escapes JSON defines (`\/`, `\\`, `\"`, the letters, `\uXXXX` with four
/// hex digits, a surrogate pair joined, a lone one U+FFFD as in
/// [`decode_string_token`]) are decoded, each decoded byte mapped to the
/// raw escape or character it comes from (one more entry: the end); any
/// other backslash is literal. One pass, linear. `None` when nothing
/// decodes, which ends the recursion.
fn decode_body(text: &str) -> Option<(String, Vec<usize>)> {
    let bytes = text.as_bytes();
    let hex = |at: usize| {
        text.get(at..at + 4)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|h| u32::from_str_radix(h, 16).ok())
    };
    let mut decoded = String::with_capacity(text.len());
    let mut raw = Vec::with_capacity(text.len() + 1);
    let mut changed = false;
    let mut k = 0;
    while k < bytes.len() {
        let start = k;
        let escaped = if bytes[k] == b'\\' {
            match bytes.get(k + 1) {
                Some(b'"') => Some((2, '"')),
                Some(b'\\') => Some((2, '\\')),
                Some(b'/') => Some((2, '/')),
                Some(b'b') => Some((2, '\u{8}')),
                Some(b'f') => Some((2, '\u{c}')),
                Some(b'n') => Some((2, '\n')),
                Some(b'r') => Some((2, '\r')),
                Some(b't') => Some((2, '\t')),
                Some(b'u') => hex(k + 2).map(|unit| {
                    let low = (bytes.get(k + 6) == Some(&b'\\') && bytes.get(k + 7) == Some(&b'u'))
                        .then(|| hex(k + 8))
                        .flatten()
                        .filter(|low| {
                            (0xD800..0xDC00).contains(&unit) && (0xDC00..0xE000).contains(low)
                        });
                    match low {
                        Some(low) => (
                            12,
                            char::from_u32(0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00))
                                .unwrap_or('\u{FFFD}'),
                        ),
                        None => (6, char::from_u32(unit).unwrap_or('\u{FFFD}')),
                    }
                }),
                _ => None,
            }
        } else {
            None
        };
        let ch = match escaped {
            Some((len, ch)) => {
                k += len;
                changed = true;
                ch
            }
            None => {
                let ch = text[k..].chars().next().unwrap_or('\u{FFFD}');
                k += ch.len_utf8();
                ch
            }
        };
        raw.extend(std::iter::repeat_n(start, ch.len_utf8()));
        decoded.push(ch);
    }
    raw.push(bytes.len());
    changed.then_some((decoded, raw))
}

/// The userinfo spans `[start, end)` of `text`, in order (see
/// [`redact_url_userinfo`]).
fn userinfo_spans(text: &str) -> Vec<(usize, usize)> {
    let mut budget = DecodeBudget {
        work: 0,
        depth: 0,
        limit: DECODE_WORK_PER_BYTE * text.len() + 4096,
    };
    userinfo_spans_within(text, &mut budget, false)
}

/// The values of the signed-URL parameters, in the text and in every
/// decoded view of it, mapped back onto the raw text: the walk and the
/// bound are the userinfo scan's (`userinfo_spans_within` with `signed`).
fn signed_query_spans(text: &str) -> Vec<(usize, usize)> {
    let mut budget = DecodeBudget {
        work: 0,
        depth: 0,
        limit: DECODE_WORK_PER_BYTE * text.len() + 4096,
    };
    userinfo_spans_within(text, &mut budget, true)
}

/// The values of the signed-URL parameters in `text` as written (no
/// decoding): the signature of a presigned or SAS URL, and `key` or `sig`
/// as a query parameter. The label stays; the span is the value. The TS
/// twin's `signedQueryValues`.
fn signed_query_values(text: &str) -> Vec<(usize, usize)> {
    static VALUES: std::sync::LazyLock<[regex::Regex; 2]> = std::sync::LazyLock::new(|| {
        [
            regex::Regex::new(
                r#"(?i)\b(?:X-Amz-(?:Signature|Credential|Security-Token)|signature)=([^&\s"'<>]+)"#,
            )
            .expect("signed query rule"),
            regex::Regex::new(r#"(?i)[?&;](?:key|sig)=([^&\s"'<>]+)"#).expect("signed query rule"),
        ]
    });
    VALUES
        .iter()
        .flat_map(|re| re.captures_iter(text))
        .filter_map(|caps| caps.get(1).map(|value| (value.start(), value.end())))
        .collect()
}

/// The bound on decoding (R1), the TS twin's: the levels decoded inside
/// one another, and the work of every level together (each level is
/// parsed, scanned and decoded once, its length counted three times),
/// whatever chain of escapes the text holds. `\u005c` repeated decodes to
/// itself shortened by five characters at each level: without the bound,
/// N levels (N frames of stack) and work quadratic in N from text a server
/// sent.
pub(crate) const MAX_DECODE_DEPTH: usize = 64;

/// The work allowed per byte of the text, over every level together (R1):
/// about ten levels of the text's full length (each costs three units per
/// byte), so a long nested dump decodes exactly where it can. A chain that
/// re-forms an escape at every level reaches this before
/// [`MAX_DECODE_DEPTH`] (64 such levels cost about 192 units per byte): the
/// depth bound is the stack's backstop.
const DECODE_WORK_PER_BYTE: usize = 32;

struct DecodeBudget {
    work: usize,
    depth: usize,
    limit: usize,
}

impl DecodeBudget {
    /// A level of `length` bytes would go past the bound: the caller masks
    /// what it would have decoded (conservative, never unmasked).
    fn past(&self, length: usize) -> bool {
        self.depth >= MAX_DECODE_DEPTH || self.work + length > self.limit
    }
}

/// One decoded level, inside `budget`: its userinfo spans mapped back onto
/// the raw text. `None` past the bound.
fn deeper(
    budget: &mut DecodeBudget,
    length: usize,
    signed: bool,
    decode: impl FnOnce() -> Option<(String, Vec<usize>)>,
) -> Option<Vec<(usize, usize)>> {
    if budget.past(length) {
        return None;
    }
    budget.work += length;
    let Some((decoded, raw)) = decode() else {
        return Some(Vec::new());
    };
    budget.depth += 1;
    let spans = userinfo_spans_within(&decoded, budget, signed)
        .into_iter()
        .map(|(a, b)| (raw[a], raw[b]))
        .collect();
    budget.depth -= 1;
    Some(spans)
}

fn userinfo_spans_within(
    text: &str,
    budget: &mut DecodeBudget,
    signed: bool,
) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    budget.work += 2 * text.len();
    let json = serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok();
    let mut spans = Vec::new();
    if !json {
        // X2: no whole-document JSON gates a mask. Text that is not JSON as
        // a whole (a prefix before a JSON dump, a suffix after it, a trailing
        // comma, single quotes) is also scanned decoded, as one string body,
        // by these same rules, and the spans are mapped back; the raw scan
        // below still runs, so decoding never masks less.
        match deeper(budget, text.len(), signed, || decode_body(text)) {
            Some(found) => spans.extend(found),
            // Past the bound with an escape still to decode: all of it.
            None if decode_body(text).is_some() => return vec![(0, text.len())],
            None => {}
        }
    }
    let mut i = 0;
    // The string token the scan is in (valid JSON only): its closing quote.
    let mut token_end: Option<usize> = None;
    while i + 3 <= bytes.len() {
        if json && token_end.is_none_or(|end| i > end) && bytes[i] == b'"' {
            let (end, escaped) = scan_string_token(bytes, i + 1);
            token_end = Some(end);
            if escaped {
                // What the token says, mapped back onto the raw characters
                // and escapes; the raw scan below still runs on the token
                // too, so decoding never masks less (an escaped newline ends
                // the decoded authority, not the raw one).
                let from = i + 1;
                match deeper(budget, end - from, signed, || {
                    Some(decode_string_token(text, from, end))
                }) {
                    Some(found) => spans.extend(found),
                    // Past the bound: the whole token is masked.
                    None => spans.push((from, end)),
                }
            }
            i += 1;
            continue;
        }
        if signed || &bytes[i..i + 3] != b"://" {
            i += 1;
            continue;
        }
        let authority = i + 3;
        let limit = match token_end {
            Some(end) if json && i < end => end,
            _ => bytes.len(),
        };
        let mut k = authority;
        let mut last_at = None;
        while k < limit {
            let b = bytes[k];
            // Whitespace does not end it (S1b): a credential with a space
            // in it would leak the part before the space.
            if matches!(b, b'/' | b'?' | b'#') {
                break;
            }
            if b == b'@' {
                last_at = Some(k);
            }
            k += 1;
        }
        let Some(at) = last_at else {
            // No userinfo: go on right after this `://`; each byte is read at
            // most twice.
            i = authority;
            continue;
        };
        spans.push((authority, at));
        i = at + 1;
    }
    if signed {
        spans.extend(signed_query_values(text));
    }
    spans
}

/// Masks the userinfo of every URL: any `://`, whatever scheme comes before
/// it (`s3://`, `postgres://`, none at all); a `://` that is not a URL only
/// over-masks (S1). Where the authority ends is the TS twin's rule
/// (`redactUrlUserinfo`, D1): the real parser decides once whether the WHOLE
/// text is JSON (`serde_json` into `IgnoredAny`: syntax only, nothing is
/// built or re-serialized). In valid JSON the authority ends at `/`, `?`,
/// `#` or the end of its string token; anything else is plain text, where no
/// quote ever ends it; whitespace never does (S1b). A string token of valid JSON that
/// holds an escape is also scanned decoded by these same rules, a document
/// serialized inside it decoded in turn, and the userinfo found there is
/// mapped back onto the raw characters and escapes; the token is scanned raw
/// as well and the union of both is masked (S1). Text that is not JSON as a
/// whole is scanned decoded too, all of it read as one string body
/// ([`decode_body`], X2), so a prefix, a suffix, a trailing comma or single
/// quotes around an escaped URL never leave it unmasked; malformed escapes
/// are literal. Each level is one linear pass and the recursion stops at the
/// first level that decodes nothing. A chain of escapes can re-form one at
/// every level (`\u005c` repeated shortens by five bytes per level), so the
/// decoding is bounded (R1): at most [`MAX_DECODE_DEPTH`] levels inside one
/// another, and 32n + 4096 units of work in all (n the text's length). A
/// level past either bound that still holds an escape is masked whole (the
/// text, or the JSON token): conservative, never unmasked. With an
/// `@` in it, the userinfo is everything up to the LAST `@`, and all of it
/// becomes the placeholder. Both twins run src/shared/redaction-cases.json,
/// the parser-agreement and escape cases included.
// What `redact` does with the URL rule alone; the tests time and check it.
#[cfg(test)]
fn redact_url_userinfo(text: &str) -> String {
    // The decoded and the raw scan of a token can find the same userinfo, or
    // overlapping ones: their union is masked once.
    let mut spans = userinfo_spans(text);
    spans.sort_by_key(|&(start, _)| start);
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut n = 0;
    while n < spans.len() {
        let (start, mut end) = spans[n];
        n += 1;
        while n < spans.len() && spans[n].0 < end {
            end = end.max(spans[n].1);
            n += 1;
        }
        out.push_str(&text[copied..start]);
        out.push_str("***REDACTED***");
        copied = end;
    }
    out.push_str(&text[copied..]);
    out
}

/// A part of the original text a rule masks, and what replaces it; an
/// e-mail span also knows its `@`, a URL userinfo span that it is one (U1).
struct Span {
    start: usize,
    end: usize,
    replacement: String,
    at: Option<usize>,
    userinfo: bool,
}

/// The spans of one pattern rule, read on the ORIGINAL text (T3): each match,
/// the leading part its replacement repeats (a field's label, `$1`) left out,
/// so the label stays visible.
fn pattern_spans(re: &regex::Regex, text: &str, template: &str) -> Vec<Span> {
    re.captures_iter(text)
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            let replaced = template.replace("$1", caps.get(1).map_or("", |g| g.as_str()));
            let kept: usize = whole
                .as_str()
                .chars()
                .zip(replaced.chars())
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| a.len_utf8())
                .sum();
            let span = Span {
                start: whole.start() + kept,
                end: whole.end(),
                replacement: replaced[kept..].to_string(),
                at: None,
                userinfo: false,
            };
            (span.end > span.start || !span.replacement.is_empty()).then_some(span)
        })
        .collect()
}

/// The identity spans the credentials do not cover ENTIRELY
/// ([`redact_with`], U1), the TS twin's `uncoveredIdentity`: one covered only
/// in part is kept and joins the union, so nothing an identity rule hid
/// becomes visible. One named exception, the one the fixed point needs: an
/// e-mail span whose local part lies inside a URL userinfo span that ends at
/// its `@` (`https://token@host`) is dropped; the userinfo already masks the
/// secret, and the host stays. Linear in the spans after the sort: the
/// credentials are merged once into sorted disjoint ranges, then the
/// identity spans are walked in start order with one index that only moves
/// forward; the userinfo spans are found by their end. `steps`, for the
/// tests, counts the comparisons.
fn uncovered_identity(
    mut identity: Vec<Span>,
    credentials: &[Span],
    steps: &mut usize,
) -> Vec<Span> {
    let mut sorted: Vec<&Span> = credentials.iter().collect();
    sorted.sort_by_key(|span| span.start);
    let mut covered: Vec<(usize, usize)> = Vec::new();
    let mut userinfo_ends: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    for span in sorted {
        *steps += 1;
        if span.userinfo {
            let start = userinfo_ends.entry(span.end).or_insert(span.start);
            *start = (*start).min(span.start);
        }
        if span.end <= span.start {
            continue;
        }
        match covered.last_mut() {
            Some(last) if span.start <= last.1 => last.1 = last.1.max(span.end),
            _ => covered.push((span.start, span.end)),
        }
    }
    identity.sort_by_key(|span| span.start);
    let mut next = 0;
    identity.retain(|span| {
        while next < covered.len() && covered[next].1 <= span.start {
            *steps += 1;
            next += 1;
        }
        *steps += 1;
        let inside =
            next < covered.len() && covered[next].0 <= span.start && span.end <= covered[next].1;
        let mail_in_userinfo = span
            .at
            .and_then(|at| userinfo_ends.get(&at))
            .is_some_and(|&start| start <= span.start);
        !inside && !mail_in_userinfo
    });
    identity
}

/// Every rule's spans, all read on the original text, masked once: the TS
/// twin's `applyRules` (T3). No rule sees another's output, so none can
/// consume a delimiter another needs, and the order of the rules changes
/// nothing. The credential spans (every rule but the identity ones) are
/// masked as their UNION; an identity span the credentials cover entirely
/// is dropped, one they cover in part joins the union, and an e-mail whose
/// local part is a URL's userinfo is that URL's ([`uncovered_identity`],
/// U1). Overlapping spans merge into one,
/// replaced by the replacement of the span that starts first; on equal
/// starts, of the longer one; then of the replacement that sorts first.
pub(crate) fn redact(s: &str) -> String {
    redact_with(s, redaction_patterns())
}

fn redact_with(s: &str, rules: &[(regex::Regex, Replacement)]) -> String {
    let mut credentials = Vec::new();
    let mut identity = Vec::new();
    for (re, replacement) in rules {
        match replacement {
            Replacement::Text(text) => credentials.extend(pattern_spans(re, s, text)),
            Replacement::UrlUserinfo => {
                credentials.extend(userinfo_spans(s).into_iter().map(|(start, end)| Span {
                    start,
                    end,
                    replacement: "***REDACTED***".to_string(),
                    at: None,
                    userinfo: true,
                }))
            }
            Replacement::SignedQuery => {
                credentials.extend(signed_query_spans(s).into_iter().map(|(start, end)| Span {
                    start,
                    end,
                    replacement: "***REDACTED***".to_string(),
                    at: None,
                    userinfo: false,
                }))
            }
            Replacement::Identity(text) => identity.extend(pattern_spans(re, s, text)),
            Replacement::Email(text) => {
                identity.extend(pattern_spans(re, s, text).into_iter().map(|span| Span {
                    at: s[span.start..].find('@').map(|at| span.start + at),
                    ..span
                }))
            }
            Replacement::Ipv4 => identity.extend(
                re.find_iter(s)
                    .filter(|m| !matches!(m.as_str(), "127.0.0.1" | "0.0.0.0"))
                    .map(|m| Span {
                        start: m.start(),
                        end: m.end(),
                        replacement: "***.***.***.***".to_string(),
                        at: None,
                        userinfo: false,
                    }),
            ),
        }
    }
    let identity = uncovered_identity(identity, &credentials, &mut 0);
    let mut spans = credentials;
    spans.extend(identity);
    spans.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then(b.end.cmp(&a.end))
            .then(a.replacement.cmp(&b.replacement))
    });
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut n = 0;
    while n < spans.len() {
        let first = &spans[n];
        let mut end = first.end;
        n += 1;
        // Touching spans merge too (U1): two masks side by side would
        // read as a home folder again on a second pass.
        while n < spans.len() && spans[n].start <= end {
            end = end.max(spans[n].end);
            n += 1;
        }
        out.push_str(&s[copied..first.start]);
        out.push_str(&first.replacement);
        copied = end;
    }
    out.push_str(&s[copied..]);
    out
}

/// The last `lines` lines of `content`, each redacted on its own.
fn redacted_tail(content: &str, lines: usize) -> String {
    let all: Vec<&str> = content.lines().collect();
    all[all.len().saturating_sub(lines)..]
        .iter()
        .map(|line| redact(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The last `lines` lines of the on-disk app log, redacted, and the file they
/// come from: the file the GUI log target writes, in a portable copy's own
/// folder too. `None` when that file does not exist.
pub(crate) async fn app_log_tail(lines: usize) -> Option<(std::path::PathBuf, String)> {
    let path = crate::portable::app_log_file()?;
    if !path.is_file() {
        return None;
    }
    let content = tokio::fs::read(&path)
        .await
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    Some((path, redacted_tail(&content, lines)))
}

#[derive(Deserialize)]
pub struct BundleInput {
    pub logs_ndjson: String,
    pub network_ndjson: String,
    pub system_info: serde_json::Value,
    pub tests_state: serde_json::Value,
    pub local_storage_keys: serde_json::Value,
    pub app_version: String,
}

#[tauri::command]
pub async fn debug_export_bundle(
    output_path: String,
    bundle: BundleInput,
) -> Result<String, String> {
    use std::fs::File;
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

    let file =
        File::create(&output_path).map_err(|e| format!("Cannot create bundle file: {}", e))?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o644);

    let write = |zip: &mut ZipWriter<File>, name: &str, body: &str| -> Result<(), String> {
        zip.start_file(name, opts)
            .map_err(|e| format!("zip start_file({}): {}", name, e))?;
        zip.write_all(body.as_bytes())
            .map_err(|e| format!("zip write({}): {}", name, e))?;
        Ok(())
    };

    let readme = format!(
        "AeroFTP diagnostic bundle\n\
         App version: {}\n\
         Generated: {}\n\
         \n\
         Contents:\n\
         - system_info.json      Static host + runtime info (already non-sensitive)\n\
         - logs.ndjson           Last unified log buffer entries (redacted on capture)\n\
         - network.ndjson        Last IPC + transfer events (redacted on capture)\n\
         - tests.json            Diagnostic test runner state snapshot\n\
         - localstorage.json     Frontend localStorage keys (size + preview only)\n\
         - aeroftp.log.tail      Last 1000 lines of the on-disk Rust log (re-redacted)\n\
         \n\
         Redaction policy:\n\
         - Tokens, Authorization headers (the whole value), JWTs, inline\n\
           URL passwords, emails, non-loopback IPv4, home directories and\n\
           32+ hex blobs are replaced with ***REDACTED*** markers across\n\
           every file in this bundle. The raw log on disk is left\n\
           untouched for the user.\n",
        bundle.app_version,
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    );

    write(&mut zip, "README.txt", &readme)?;
    write(
        &mut zip,
        "system_info.json",
        &serde_json::to_string_pretty(&bundle.system_info).unwrap_or_else(|_| "{}".into()),
    )?;
    write(&mut zip, "logs.ndjson", &bundle.logs_ndjson)?;
    write(&mut zip, "network.ndjson", &bundle.network_ndjson)?;
    write(
        &mut zip,
        "tests.json",
        &serde_json::to_string_pretty(&bundle.tests_state).unwrap_or_else(|_| "{}".into()),
    )?;
    write(
        &mut zip,
        "localstorage.json",
        &serde_json::to_string_pretty(&bundle.local_storage_keys).unwrap_or_else(|_| "{}".into()),
    )?;

    // Tail of the on-disk Rust log, read where the GUI log target writes it.
    if let Some((_, tail)) = app_log_tail(1000).await {
        write(&mut zip, "aeroftp.log.tail", &tail)?;
    }

    zip.finish().map_err(|e| format!("zip finish: {}", e))?;
    Ok(output_path)
}

// ─── T6: provider self-test (active connection, list current dir) ──────────
//
// Conservative scope: list the current remote directory only. No mkdir / put /
// delete on the live server, the user controls which server is targeted via
// the existing connection. A future extension can opt into a write-cycle in
// an `aeroftp-self-test/` namespace, gated by a checkbox in the UI.

#[tauri::command]
pub async fn debug_test_provider_selftest(
    state: tauri::State<'_, AppState>,
) -> Result<TestResult, String> {
    let t0 = Instant::now();
    let mut ftp = state.ftp_manager.lock().await;
    if !ftp.is_connected() {
        return Ok(TestResult::skipped(
            t0,
            "No active FTP/SFTP session (provider read-only test needs one)",
        ));
    }
    match ftp.list_files().await {
        Ok(files) => Ok(TestResult::pass(
            t0,
            format!("Remote listing OK ({} entries)", files.len()),
        )),
        Err(e) => Ok(TestResult::fail(t0, format!("Listing failed: {}", e))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two ways the scan reads a text: one JSON document by its string
    /// tokens, or anything else as a whole decoded body.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum ScanPath {
        Document,
        Text,
    }
    use ScanPath::{Document, Text};

    fn scan_path(text: &str) -> ScanPath {
        match serde_json::from_str::<serde::de::IgnoredAny>(text) {
            Ok(_) => Document,
            Err(_) => Text,
        }
    }

    /// `linear_time::assert_linear` for the redaction scans, on the path the
    /// input is meant to take: the whole and its parts must both take it, or
    /// each side times a different scan, or both time one the input does not
    /// mean to test.
    fn assert_linear_on<R>(
        path: ScanPath,
        what: &str,
        n: usize,
        input: impl Fn(usize) -> String,
        run: impl Fn(&str) -> R,
    ) {
        for (side, text) in [("whole", input(n)), ("tenth part", input(n / 10))] {
            assert_eq!(
                scan_path(&text),
                path,
                "{what}: the {side} takes a different path"
            );
        }
        crate::linear_time::assert_linear(what, n, input, run);
    }

    /// `assert_linear_on` for an input that is not one JSON document.
    fn assert_linear<R>(
        what: &str,
        n: usize,
        input: impl Fn(usize) -> String,
        run: impl Fn(&str) -> R,
    ) {
        assert_linear_on(Text, what, n, input, run);
    }

    #[test]
    #[should_panic(expected = "JSON lines: the tenth part takes a different path")]
    fn the_ratio_refuses_parts_that_are_json_when_the_whole_is_not() {
        let log = |n: usize| vec![r#"{"v":"x"}"#; n / 10_000].join("\n");
        assert_linear("JSON lines", 100_000, log, redact_url_userinfo);
    }

    #[test]
    #[should_panic(expected = "no document: the whole takes a different path")]
    fn the_ratio_refuses_a_document_input_that_is_not_json_on_either_side() {
        assert_linear_on(
            Document,
            "no document",
            100_000,
            |n| "{".repeat(n),
            redact_url_userinfo,
        );
    }

    #[derive(Deserialize)]
    struct RedactionCase {
        name: String,
        input: String,
        expected: String,
    }

    /// The cases `src/utils/redactSensitive.test.ts` runs through the frontend
    /// table: both tables apply one policy, so a rule changed on one side only
    /// turns the other side's test red.
    fn redaction_cases() -> Vec<RedactionCase> {
        serde_json::from_str(include_str!("../../src/shared/redaction-cases.json"))
            .expect("redaction cases parse")
    }

    /// Every case whose `redact` of `input(case)` is not `expected(case)`.
    fn mismatches(input: fn(&RedactionCase) -> &str) -> Vec<String> {
        redaction_cases()
            .iter()
            .filter_map(|case| {
                let got = redact(input(case));
                (got != case.expected)
                    .then(|| format!("{}: got {got:?}, want {:?}", case.name, case.expected))
            })
            .collect()
    }

    /// A JSON array of `n / 10_000` findings, each a URL with a 1 KB payload
    /// serialized inside twelve levels of JSON. Each level escapes the quotes
    /// and backslashes of the ones below, about 16 KB per finding, so the
    /// array grows with `n` as a whole: one URL with an `n`-byte payload
    /// carried those 16 KB once, and its tenth parts carried them ten times.
    /// The whole and each part are one JSON document, so both take the same
    /// scan.
    fn twelve_level_log(n: usize) -> String {
        let finding = (0..12).fold(format!("ftp://u:p@h/{}", "x".repeat(1_000)), |inner, _| {
            serde_json::json!({ "v": inner }).to_string()
        });
        format!("[{}]", vec![finding; n / 10_000].join(","))
    }

    /// The nesting input catches a quadratic: work quadratic in its bytes is
    /// past the bound. As one URL with a 100k payload, the twelve levels'
    /// fixed escapes gave the ten parts 2.3 times the whole's bytes, and the
    /// same work read under the bound.
    #[test]
    fn a_quadratic_on_the_twelve_level_input_is_past_the_bound() {
        // Quadratic in the bytes, scaled down: every 100th byte against
        // every earlier one.
        let pairs = |text: &str| {
            let bytes = text.as_bytes();
            let sampled: Vec<u64> = bytes.iter().step_by(100).map(|&b| u64::from(b)).collect();
            (0..sampled.len())
                .map(|i| sampled[..i].iter().map(|b| b ^ sampled[i]).sum::<u64>())
                .sum::<u64>()
        };
        for n in [100_000, 10_000] {
            assert_eq!(
                scan_path(&twelve_level_log(n)),
                Document,
                "twelve levels at {n}"
            );
        }
        let (whole, parts) = crate::linear_time::whole_and_parts(100_000, twelve_level_log, pairs);
        assert!(
            whole >= parts * crate::linear_time::BOUND,
            "a quadratic read as linear: {whole:?} whole, {parts:?} in ten parts"
        );
    }

    /// H9: the URL userinfo scan is linear by construction: long
    /// adversarial inputs (backslashes with no `@`, colons, bare `://`) take
    /// the same time whole as in ten parts, through the whole pipeline too.
    #[test]
    fn the_url_userinfo_scan_stays_linear_on_adversarial_input() {
        type Input = (&'static str, usize, ScanPath, fn(usize) -> String);
        let inputs: [Input; 18] = [
            ("backslashes after a colon", 200_000, Text, |n| {
                format!("ftp://bob:{}x", "\\".repeat(n))
            }),
            ("backslashes after an escaped colon", 200_000, Text, |n| {
                format!("ftp://bob\\:{}", "\\".repeat(n))
            }),
            ("colons", 200_000, Text, |n| {
                format!("ftp://{}", ":".repeat(n))
            }),
            ("bare ://", 100_000, Text, |n| {
                format!("{}{}", "x".repeat(n), "://".repeat(n))
            }),
            ("schemes", 50_000, Text, |n| "ftp://ftp://".repeat(n)),
            // D1: long whitespace and many strings, valid JSON and not, and
            // a large valid JSON document with URLs throughout.
            ("whitespace in a token", 200_000, Document, |n| {
                format!("{{\"a\":\"{}ftp://u:p@h\"}}", " ".repeat(n))
            }),
            ("a JSON array of URLs", 20_000, Document, |n| {
                serde_json::to_string(
                    &(0..n)
                        .map(|k| format!("ftp://u{k}:p@h{k}/x"))
                        .collect::<Vec<_>>(),
                )
                .unwrap()
            }),
            ("strings then text", 20_000, Text, |n| {
                serde_json::to_string(&vec!["s"; n]).unwrap() + " tail"
            }),
            ("quotes", 200_000, Text, |n| "\"".repeat(n) + "ftp://u:p@h"),
            ("a JSON document of rows", 20_000, Document, |n| {
                serde_json::json!({ "rows": (0..n).map(|k| serde_json::json!({
                    "id": k,
                    "url": format!("https://user{k}:secret@host{k}.example/p"),
                    "note": "x@y",
                })).collect::<Vec<_>>() })
                .to_string()
            }),
            // S1: 20k escaped tokens, each decoded once; a document of 20k
            // URLs serialized inside one string; twelve levels of nesting.
            ("escaped tokens", 20_000, Document, escaped_url_tokens),
            ("URLs serialized in a string", 20_000, Document, |n| {
                serde_json::json!({ "log": serde_json::to_string(
                    &(0..n)
                        .map(|k| format!("ftp://u{k}:p@h{k}/x"))
                        .collect::<Vec<_>>(),
                )
                .unwrap() })
                .to_string()
            }),
            (
                "twelve levels of nesting",
                100_000,
                Document,
                twelve_level_log,
            ),
            // X2: long lines that are not JSON, full of backslashes, decoded
            // as a string body at every level: a backslash run halves at each one
            // (chains that re-form an escape are R1's, below).
            ("a backslash run", 400_000, Text, |n| {
                format!("log: {} https:\\/\\/bob:hunter2@h/p", "\\".repeat(n))
            }),
            ("backslashes between letters", 100_000, Text, |n| {
                format!("log: {} https:\\/\\/bob:hunter2@h/p", "x\\y".repeat(n))
            }),
            ("escaped slashes", 200_000, Text, |n| {
                format!("log: {}", "\\/".repeat(n))
            }),
            ("cut unicode escapes", 100_000, Text, |n| {
                format!("log: {}\\u0040", "\\u00".repeat(n))
            }),
            ("an unterminated token", 200_000, Text, |n| {
                format!("log: {{\"a\":\"{}{}\"", "x".repeat(n), "\\".repeat(16))
            }),
        ];
        for (what, n, path, input) in inputs {
            assert_linear_on(path, what, n, input, redact_url_userinfo);
        }
        // X2: masked at its level, whatever the backslashes before it.
        type Line = fn(usize) -> String;
        let runs: [(&str, usize, Line); 2] = [
            ("a backslash run, redacted", 400_000, |n| {
                format!("log: {} https:\\/\\/bob:hunter2@h/p", "\\".repeat(n))
            }),
            ("backslashes between letters, redacted", 100_000, |n| {
                format!("log: {} https:\\/\\/bob:hunter2@h/p", "x\\y".repeat(n))
            }),
        ];
        for (what, n, line) in runs {
            assert!(!redact(&line(n)).contains("hunter2"), "{what}");
            assert_linear(what, n, line, redact);
        }
        let finding = |n: usize| format!("ftp://bob:{}x", "\\".repeat(n));
        assert_eq!(redact(&finding(20_000)), finding(20_000));
        assert_linear("a finding with no @", 20_000, finding, redact);
    }

    /// R1 (CodeRabbit 4575254533, Greptile 4575199182): chains of escapes
    /// that re-form an escape at every level. Without a bound, `\`
    /// repeated N times is N levels and work quadratic in N (and N frames of
    /// stack): the decoding stops at `MAX_DECODE_DEPTH` levels or 32n + 4096
    /// units of work, and what is past the bound is masked whole, never
    /// returned unmasked. The TS twin runs the same chains.
    #[test]
    fn the_decoding_stays_bounded_on_self_recreating_escapes() {
        type Chain = (&'static str, fn(usize) -> String);
        let chains: [Chain; 4] = [
            ("the bot's chain", |n| {
                format!("log: \\{}", "u005c".repeat(n))
            }),
            ("a backslash run that re-forms \\u", |n| {
                format!("log: {}{}", "\\\\".repeat(n), "u005c".repeat(n))
            }),
            ("escaped backslashes mixed with \\/", |n| {
                format!("log: {}", "\\u005c\\/".repeat(n))
            }),
            ("an escaped quote chain", |n| {
                format!("log: \"{}\"", "\\u005c\\u0022".repeat(n))
            }),
        ];
        let url = r" https:\/\/bob:hunter2@host/p";
        for (name, chain) in chains {
            for n in [10_000, 100_000] {
                for input in [chain(n), chain(n) + url] {
                    // A stack depth of n would overflow here: it is bounded.
                    let masked = redact_url_userinfo(&input);
                    assert!(!masked.contains("hunter2"), "{name} at {n}");
                    assert!(!redact(&input).contains("hunter2"), "{name} at {n}");
                    assert_eq!(redact_url_userinfo(&masked), masked, "{name} at {n}");
                }
            }
            // Unbounded, the work is quadratic in the chain: it would take
            // ten times longer whole than in ten parts.
            assert_linear(name, 30_000, chain, redact_url_userinfo);
            assert_linear(name, 30_000, |n| chain(n) + url, redact_url_userinfo);
        }
        // Within the bound, decoded to the end: the userinfo alone.
        assert_eq!(
            redact_url_userinfo(r"log: https:\/\/bob:hunter2@host/p"),
            r"log: https:\/\/***REDACTED***@host/p"
        );
        // Past the bound: conservative (the work bound ends first on such a
        // chain, at 32n + 4096; see the depth pin below).
        let long = format!(
            "log: \\{}{url}",
            "u005c".repeat(super::MAX_DECODE_DEPTH + 10)
        );
        assert_eq!(redact_url_userinfo(&long), "***REDACTED***");
    }

    /// A long dump nested four levels deep: inside the work bound (32n), so
    /// it is masked exactly, never the whole line.
    #[test]
    fn a_url_four_decodes_deep_in_a_line_over_8_kb_is_masked_exactly() {
        let escape = |s: &str| s.replace('\\', "\\\\").replace('/', "\\/");
        let deep = |s: &str| escape(&escape(&escape(&escape(s))));
        let pad = "x".repeat(9_000);
        let line = format!("{pad} {}bob:hunter2@host{}", deep("https://"), deep("/p"));
        assert!(line.len() > 8 * 1024);
        assert_eq!(
            redact_url_userinfo(&line),
            format!(
                "{pad} {}***REDACTED***@host{}",
                deep("https://"),
                deep("/p")
            )
        );
    }

    /// The depth bound on its own, with no work limit: past
    /// `MAX_DECODE_DEPTH` levels the level is masked whole; below it, exactly.
    #[test]
    fn past_the_depth_bound_the_level_is_masked_whole_with_no_work_limit() {
        let url = r" https:\/\/bob:hunter2@host/p";
        let chain = |links: usize| format!("log: \\{}{url}", "u005c".repeat(links));
        let unlimited = || super::DecodeBudget {
            work: 0,
            depth: 0,
            limit: usize::MAX,
        };
        let past = chain(super::MAX_DECODE_DEPTH + 10);
        // The signed-query scan walks the same levels under the same bound.
        for signed in [false, true] {
            assert!(
                super::userinfo_spans_within(&past, &mut unlimited(), signed)
                    .contains(&(0, past.len())),
                "signed: {signed}"
            );
        }
        let below = chain(super::MAX_DECODE_DEPTH - 2);
        let spans = super::userinfo_spans_within(&below, &mut unlimited(), false);
        assert!(!spans.is_empty());
        for (a, b) in spans {
            assert_eq!(&below[a..b], "bob:hunter2");
        }
    }

    /// `[ "https:\/\/u0:p\u0040h0\/x", ... ]`: every delimiter escaped.
    fn escaped_url_tokens(count: usize) -> String {
        let tokens: Vec<String> = (0..count)
            .map(|n| format!(r#""https:\/\/u{n}:p\u0040h{n}\/x""#))
            .collect();
        format!("[{}]", tokens.join(","))
    }

    /// S1: every URL of a 20k escaped-token document is masked at its own
    /// token, and the result is a fixed point.
    #[test]
    fn every_escaped_url_token_is_masked_at_its_own_token() {
        let masked = redact_url_userinfo(&escaped_url_tokens(20_000));
        assert_eq!(masked.matches("***REDACTED***").count(), 20_000);
        assert!(!regex::Regex::new(r"u\d+:p").unwrap().is_match(&masked));
        assert_eq!(redact_url_userinfo(&masked), masked);
    }

    #[test]
    fn redact_follows_the_shared_cases() {
        let wrong = mismatches(|case| &case.input);
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn the_matrix_of_secret_fields_never_leaks_a_value() {
        let probes = crate::authorization_redaction::matrix::secret_field_probes();
        crate::authorization_redaction::matrix::assert_redacted(redact, &probes);
    }

    #[test]
    fn the_matrix_of_authorization_schemes_never_leaks_a_credential() {
        let probes = crate::authorization_redaction::matrix::authorization_probes();
        crate::authorization_redaction::matrix::assert_redacted(redact, &probes);
    }

    #[test]
    fn what_is_not_a_secret_field_stays() {
        for line in crate::authorization_redaction::matrix::unchanged_lines() {
            assert_eq!(redact(&line), line);
        }
    }

    #[test]
    fn a_redacted_line_redacts_to_itself() {
        let wrong = mismatches(|case| &case.expected);
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The policy once lost its IPv4 rule without a word: `regex` rejects the
    /// look-around it was written with and the rule was dropped on the error.
    /// T3: the identity spans a credential covers are dropped in one walk.
    /// 20k URLs whose `secret@host` is also an e-mail, and 20k e-mails beside
    /// them; half of them redacted as fast whole as in ten parts; and the
    /// walk's comparisons, counted: linear in the spans.
    #[test]
    fn the_identity_spans_a_credential_covers_are_dropped_in_linear_time() {
        let n = 20_000;
        let lines = |n: usize| {
            (0..n)
                .map(|k| format!("ftp://user{k}:secret@host{k}.example/x"))
                .chain((0..n).map(|k| format!("mail{k}@x{k}.example")))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let input = lines(n);
        let out = redact(&input);
        assert_linear("URLs and e-mails", n / 2, lines, redact);
        assert!(!out.contains("secret") && !out.contains("user1:"));
        assert_eq!(
            regex::Regex::new(r"ftp://\*\*\*REDACTED\*\*\*@host\d+\.example/x")
                .unwrap()
                .find_iter(&out)
                .count(),
            n
        );
        assert_eq!(out.matches(" ***@***").count(), n);

        let span = |start: usize, end: usize| Span {
            start,
            end,
            replacement: "x".to_string(),
            at: None,
            userinfo: false,
        };
        let credentials: Vec<Span> = (0..n).map(|k| span(10 * k, 10 * k + 5)).collect();
        let identity: Vec<Span> = (0..2 * n).map(|k| span(5 * k, 5 * k + 3)).collect();
        let mut steps = 0;
        assert_eq!(
            uncovered_identity(identity, &credentials, &mut steps).len(),
            n
        );
        assert!(steps <= 2 * (n + 2 * n), "{steps} comparisons");
    }

    /// T3: every rule reads the original text, so the order of the rules
    /// means nothing: any order gives the same output on every shared case.
    #[test]
    fn the_order_of_the_rules_changes_nothing() {
        let rules: Vec<(regex::Regex, Replacement)> = redaction_patterns()
            .iter()
            .map(|(re, replacement)| (re.clone(), *replacement))
            .collect();
        // A fixed shuffle, so a failure can be replayed.
        let mut seed: u64 = 7;
        for _ in 0..8 {
            let mut shuffled = rules.clone();
            for i in (1..shuffled.len()).rev() {
                seed = (seed * 1103515245 + 12345) % 2147483648;
                shuffled.swap(i, (seed % (i as u64 + 1)) as usize);
            }
            for case in redaction_cases() {
                assert_eq!(
                    redact_with(&case.input, &shuffled),
                    redact(&case.input),
                    "{}",
                    case.name
                );
            }
        }
    }

    #[test]
    fn every_redaction_rule_compiles() {
        for (pattern, _) in REDACTION_RULES {
            if let Err(e) = regex::Regex::new(pattern) {
                panic!("redaction rule {pattern:?} does not compile: {e}");
            }
        }
        assert_eq!(redaction_patterns().len(), REDACTION_RULES.len());
    }

    /// What the bundle and the MCP snapshot carry: the tail's last lines, each
    /// redacted, with a Basic credential and a public address among them.
    #[test]
    fn the_log_tail_redacts_what_it_keeps() {
        let log = "old line\n\
                   GET /x Authorization: Basic dXNlcjpwYXNz\n\
                   peer 203.0.113.9 and 127.0.0.1";
        assert_eq!(
            redacted_tail(log, 2),
            "GET /x authorization: ***REDACTED***\n\
             peer ***.***.***.*** and 127.0.0.1"
        );
        assert_eq!(redacted_tail("", 5), "");
        assert_eq!(redacted_tail("one", 5), "one");
    }
}
