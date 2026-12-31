// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AI Provider Integration Module for AeroFTP
// Supports: Google Gemini, OpenAI, Anthropic, xAI, OpenRouter, Ollama

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use std::time::Duration;

/// Shared HTTP client with connection pooling and timeouts for AI provider requests.
///
/// Both AI clients carry API keys in `x-api-key` and `x-goog-api-key`, which
/// reqwest does not strip on a cross-origin redirect, so they only follow
/// redirects that stay on the origin addressed (a custom base URL included).
pub static AI_HTTP_CLIENT: LazyLock<reqwest::Client> =
    LazyLock::new(|| ai_http_client(Duration::from_secs(120)));

/// Shared HTTP client for a reply that arrives whole. The provider sends nothing
/// until the last token is written, and a long reply takes more than the two
/// minutes of [`AI_HTTP_CLIENT`]; the user can stop it before.
pub static AI_REPLY_CLIENT: LazyLock<reqwest::Client> =
    LazyLock::new(|| ai_http_client(Duration::from_secs(600)));

fn ai_http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .redirect(crate::providers::redirect_policy::same_origin_redirect_policy())
        .build()
        .expect("Failed to create AI HTTP client")
}

/// Shared HTTP client for streaming (no read timeout, only connect timeout).
/// Pool idle timeout prevents zombie connections from stalled providers.
pub static AI_STREAM_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(300))
        .redirect(crate::providers::redirect_policy::same_origin_redirect_policy())
        .build()
        .unwrap_or_default()
});

/// Most bytes read from an AI endpoint's error body (4 MiB). Provider error
/// JSON is short; a larger body is refused while it arrives.
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Most bytes read from a whole AI JSON reply or model catalog (32 MiB).
/// OpenRouter's `/models` catalog is a few MiB and a whole chat reply is a
/// few hundred KiB, so legitimate answers stay well under it.
pub(crate) const MAX_JSON_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Most wire bytes read from a streaming AI reply (32 MiB). Bounds the state
/// accumulated across many short SSE or NDJSON lines, which a per-line buffer
/// limit alone does not bound.
pub(crate) const MAX_STREAM_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Most bytes of one line of Ollama pull progress before its newline (1 MiB).
/// A pull stream can run for hours, so only its line buffer is capped.
const MAX_PULL_LINE_BYTES: usize = 1024 * 1024;

/// Safely truncate a string at a UTF-8 character boundary
pub(crate) fn truncate_safe(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    // Find the last valid char boundary at or before max_bytes
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Strip API keys, bearer tokens, and sensitive headers from error messages.
///
/// Public so the CLI-agent / orchestrate surface in the `aeroftp-cli` binary can
/// scrub provider/tool error strings before they enter model context (MCP-02),
/// matching the MCP and AI-stream paths.
///
/// An `Authorization` header loses its whole value (`Basic dXNlcjpwYXNz` is a
/// password, so the scheme is not enough): see `authorization_redaction`.
/// Those rules come first, so `Authorization: Bearer sk-...` is one marker.
pub fn sanitize_error_message(msg: &str) -> String {
    sanitize_around(msg, |_| Vec::new())
}

/// [`sanitize_error_message`] for a text that can hold secrets no pattern can
/// find, whose places `known` gives. They have to go after this, because one can
/// be part of a label (`api-key` in `x-api-key: ...`) and without the label the
/// credential behind it would stay. What a rule takes out grows to the whole of
/// each secret it touches, so none is left cut in half.
pub(crate) fn sanitize_around(
    msg: &str,
    known: impl Fn(&str) -> Vec<std::ops::Range<usize>>,
) -> String {
    static RULES: LazyLock<Vec<(regex::Regex, &'static str)>> = LazyLock::new(|| {
        [
            (
                crate::authorization_redaction::IN_JSON_STRING,
                "$1[REDACTED]",
            ),
            (crate::authorization_redaction::QUOTED, "$1\"[REDACTED]\""),
            (
                crate::authorization_redaction::credentials!(r"\[REDACTED\]"),
                "authorization: [REDACTED]",
            ),
            (r"[?&]key=[^&\s\)]*", "[REDACTED]"), // Google key= query parameter
            (r"sk-ant-[A-Za-z0-9_\-]{20,}", "[REDACTED]"), // Anthropic API keys (check before generic sk-)
            (r"sk-[A-Za-z0-9_\-]{20,}", "[REDACTED]"),     // OpenAI API keys
            (r"nvapi-[A-Za-z0-9_\-]{20,}", "[REDACTED]"),  // NVIDIA API keys
            (r"xai-[A-Za-z0-9_\-]{20,}", "[REDACTED]"),    // xAI API keys
            (r"nt_live_[A-Za-z0-9_\-]{20,}", "[REDACTED]"), // Neon AI Gateway tokens
            (
                r"\b(?:gh[oprsu]|github_pat)_[A-Za-z0-9._\-]{20,}",
                "[REDACTED]",
            ), // GitHub tokens
            (r"(?i)Bearer\s+[A-Za-z0-9._\-/+=]{20,}", "[REDACTED]"), // Bearer tokens in error bodies
            (r"(?i)x-api-key:\s*\S+", "[REDACTED]"),                 // x-api-key header reflections
        ]
        .into_iter()
        // A rule that does not compile must stop the scrub, not vanish from it.
        .map(|(pattern, replacement)| {
            let re = regex::Regex::new(pattern)
                .unwrap_or_else(|e| panic!("error-scrub rule {pattern:?} does not compile: {e}"));
            (re, replacement)
        })
        .collect()
    });

    let mut result = msg.to_string();
    for (re, replacement) in RULES.iter() {
        // In order and apart, so that a match is compared only with those near it:
        // a provider can repeat a key thousands of times.
        let mut found = known(&result);
        found.sort_unstable_by_key(|place| (place.start, place.end));
        let mut places: Vec<std::ops::Range<usize>> = Vec::with_capacity(found.len());
        for place in found {
            match places.last_mut() {
                Some(last) if place.start < last.end => last.end = last.end.max(place.end),
                _ => places.push(place),
            }
        }
        let mut near = 0;
        let (mut clean, mut done) = (String::new(), 0);
        for found in re.captures_iter(&result) {
            let whole = found.get(0).expect("a match has a whole").range();
            let mut taken = whole.clone();
            while places
                .get(near)
                .is_some_and(|place| place.end <= whole.start)
            {
                near += 1;
            }
            for place in places[near..]
                .iter()
                .take_while(|place| place.start < whole.end)
            {
                taken = taken.start.min(place.start)..taken.end.max(place.end);
            }
            // In what the match before it took.
            if taken.start >= done {
                clean.push_str(&result[done..taken.start]);
                found.expand(replacement, &mut clean);
            }
            done = done.max(taken.end);
        }
        clean.push_str(&result[done..]);
        result = clean;
    }
    result
}

/// Shown in place of an error that has a short key in it.
const SHORT_KEY_IN_ERROR: &str = "the error text is not shown because it may contain the API key. Only a key of 8 or more characters can be cut out of it.";

/// The start of a provider's error text, without the key that was sent to it:
/// some keys have no prefix a pattern could find, and a provider can repeat
/// what it received. The scrub comes before the cut, because a key cut in half
/// no longer looks like one, and before the key, which can be in a label it
/// reads. The letters of a key of fewer than eight characters can be in
/// ordinary words, and marking them would show it: the text that has them is
/// left out, but for the HTTP status. `ollama` is no key: the app sends it
/// where none is needed.
pub(crate) fn provider_error_text(text: &str, key: Option<&str>, max_bytes: usize) -> String {
    let mut text = text.to_string();
    let key = key.map(str::trim);
    if let Some(key) = key.filter(|key| !key.is_empty() && *key != "ollama") {
        // As sent, also with any of its characters as a URL carries them, and as
        // JSON may escape it.
        let forms = [key.to_string(), key.replace('/', "\\/")];
        if key.chars().count() >= 8 {
            text = crate::providers::redact_secret_values(&text, &forms);
        } else if crate::providers::contains_any_spelling(&text, &forms) {
            text = match leading_http_status(&text) {
                Some(status) => format!("HTTP {status}: {SHORT_KEY_IN_ERROR}"),
                None => SHORT_KEY_IN_ERROR.to_string(),
            };
        }
    }
    truncate_safe(&sanitize_error_message(&text), max_bytes).to_string()
}

/// The status an error of this module starts with, as `HTTP 401 ...` or
/// `[401 ...]`. Only the number is read: what follows can be the provider's.
fn leading_http_status(error: &str) -> Option<reqwest::StatusCode> {
    let error = error.strip_prefix("API error: ").unwrap_or(error);
    let status = error
        .strip_prefix("HTTP ")
        .or_else(|| error.strip_prefix('['))?;
    let status: u16 = status.get(..3)?.parse().ok()?;
    (100..600)
        .contains(&status)
        .then(|| reqwest::StatusCode::from_u16(status).ok())?
}

/// Whether a server refused the sign-in. Its own words can then repeat the
/// password (`530 Login incorrect: hunter2`), where no pattern can tell it from
/// the rest. The app asks the same in `signInRefused`
/// (`src/components/DevTools/aiChatToolOutcome.ts`): change both.
pub(crate) fn sign_in_refused(reason: &str) -> bool {
    static REFUSALS: LazyLock<regex::RegexSet> = LazyLock::new(|| {
        regex::RegexSet::new([
            r"(?i)(?:authentication|log-?in|sign-?in) (?:failed|incorrect|rejected|refused)|AuthenticationFailed",
            // The codes of HTTP, FTP and SMTP for it, where a code stands: `a.ts:401:7` is a line.
            r"\[(?:401|530|535)\]|(?:^|:\s+|\()(?:401|530|535)(?:$|[\s:)-])",
            r"(?i)\b(?:status|code|error|https?(?:/[\d.]+)?)[\s:=]+(?:401|530|535)\b",
        ])
        .expect("the sign-in patterns compile")
    });
    REFUSALS.is_match(reason)
}

/// The error of a tool as a model may read it: without the credentials a pattern
/// can find, and with none of the server's words when it refused the sign-in.
pub fn safe_tool_error(reason: &str) -> String {
    if sign_in_refused(reason) {
        return "The server refused the sign-in. Check the user name and the password or key saved for it.".to_string();
    }
    sanitize_error_message(reason)
}

/// The `anthropic-version` header of every Anthropic API call. Anthropic
/// accepts only the versions it publishes; `2023-06-01` is the current one, and
/// prompt caching, extended thinking and tool use all work with it. The
/// `2025-04-15` sent by the chat, the model list and the stream since v2.0.0 is
/// not a version: every such call came back `400 invalid_request_error,
/// "anthropic-version: \"2025-04-15\" is not a valid version"`.
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";

/// `builder` with the two headers every Anthropic API call carries: the key in
/// `x-api-key` (Anthropic does not read `Authorization: Bearer`) and
/// [`ANTHROPIC_VERSION`]. The one place they are set, so a call cannot send one
/// without the other or a version of its own.
pub(crate) fn with_anthropic_auth(
    builder: reqwest::RequestBuilder,
    api_key: &str,
) -> reqwest::RequestBuilder {
    builder
        .header("x-api-key", api_key)
        .header("anthropic-version", ANTHROPIC_VERSION)
}

/// The Messages endpoint for an Anthropic base URL. The default base ends in
/// `/v1`; a profile saved with the bare host (`https://api.anthropic.com`, the
/// CLI default before) gets the `/v1` it needs. A base with any other path,
/// such as a gateway prefix, is used as configured.
pub(crate) fn anthropic_messages_url(base_url: &str) -> String {
    anthropic_endpoint_url(base_url, "messages")
}

/// The Models endpoint, resolved like [`anthropic_messages_url`]: the model
/// list and the settings test used `{base}/models` as typed, which on the bare
/// host is `/models`, a path Anthropic does not serve.
pub(crate) fn anthropic_models_url(base_url: &str) -> String {
    anthropic_endpoint_url(base_url, "models")
}

fn anthropic_endpoint_url(base_url: &str, endpoint: &str) -> String {
    let base = base_url.trim();
    let Ok(mut url) = reqwest::Url::parse(base) else {
        return format!("{}/{endpoint}", base.trim_end_matches('/'));
    };
    // The endpoint goes on the path, so a query string (a gateway's region or
    // key parameter) stays after it; a fragment is never sent and is dropped.
    url.set_fragment(None);
    let path = url.path().trim_end_matches('/');
    let full_path = if path.is_empty() {
        format!("/v1/{endpoint}")
    } else {
        format!("{path}/{endpoint}")
    };
    url.set_path(&full_path);
    url.to_string()
}

#[cfg(test)]
mod anthropic_request_tests {
    use super::{anthropic_models_url, with_anthropic_auth, ANTHROPIC_VERSION};

    /// The two headers Anthropic reads, and no Bearer header it would ignore.
    #[test]
    fn an_anthropic_call_carries_the_key_and_the_published_version() {
        let request = with_anthropic_auth(
            reqwest::Client::new().get("https://api.anthropic.com/v1/models"),
            "test-key",
        )
        .build()
        .unwrap();
        let headers = request.headers();
        assert_eq!(headers["x-api-key"], "test-key");
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert_eq!(ANTHROPIC_VERSION, "2023-06-01");
        assert!(headers.get("authorization").is_none());
    }

    /// Every Anthropic call goes through `with_anthropic_auth`: no other line
    /// in the AI clients names the version header. Three call sites each set
    /// their own until 2026-10, two of them with a version Anthropic refuses.
    #[test]
    fn no_anthropic_call_sets_its_own_version() {
        for (file, source) in [
            ("ai.rs", include_str!("ai.rs")),
            ("ai_stream.rs", include_str!("ai_stream.rs")),
            ("ai_native.rs", include_str!("ai_native.rs")),
        ] {
            let setters = source
                .lines()
                .filter(|line| line.contains(".header(\"anthropic-version\""))
                .count();
            let expected = if file == "ai.rs" { 1 } else { 0 };
            assert_eq!(
                setters, expected,
                "{file} sets anthropic-version {setters} time(s)"
            );
        }
    }

    #[test]
    fn the_models_endpoint_gets_the_v1_the_bare_host_lacks() {
        assert_eq!(
            anthropic_models_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            anthropic_models_url("https://api.anthropic.com/v1/"),
            "https://api.anthropic.com/v1/models"
        );
    }
}

#[cfg(test)]
mod anthropic_messages_url_tests {
    use super::anthropic_messages_url;

    /// The endpoint is appended to the URL path, not to the raw string, so a
    /// query string stays after it: `.../v1?region=eu` became
    /// `.../v1?region=eu/messages`, which still targeted `/v1`.
    #[test]
    fn the_endpoint_goes_on_the_path_and_keeps_the_query() {
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/v1/"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://gateway.example/v1?region=eu"),
            "https://gateway.example/v1/messages?region=eu"
        );
        // Only the path loses its trailing slash: a query value keeps its own.
        assert_eq!(
            anthropic_messages_url("https://gateway.example/v1?key=abc/"),
            "https://gateway.example/v1/messages?key=abc/"
        );
        assert_eq!(
            anthropic_messages_url("https://gateway.example/proxy/anthropic#frag"),
            "https://gateway.example/proxy/anthropic/messages"
        );
    }
}

// Provider types
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum AIProviderType {
    Google,
    OpenAI,
    Bedrock,
    Anthropic,
    Xai,
    OpenRouter,
    Ollama,
    Custom,
    Kimi,
    Qwen,
    DeepSeek,
    Mistral,
    Groq,
    Perplexity,
    Cohere,
    Together,
    Ai21,
    Cerebras,
    #[serde(rename = "sambanova")]
    SambaNova,
    Fireworks,
    Nvidia,
    #[serde(rename = "zai")]
    Zai,
    Hyperbolic,
    Novita,
    Yi,
    Kilo,
    Neon,
}

// Image attachment for vision models
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// Base64-encoded image data (no data URI prefix)
    pub data: String,
    /// MIME type: "image/jpeg", "image/png", "image/gif", "image/webp"
    pub media_type: String,
}

// Chat message
/// Minimal tool call echo stored on assistant ChatMessage for OpenAI/Cohere format compliance.
/// When the assistant requests tool calls, we echo them back so the API can pair tool results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallEcho {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Opaque provider output, scoped to one foreground turn. Never persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_turn: Option<crate::ai_native::NativeTurn>,
    pub role: String,
    pub content: String,
    /// Optional image attachments for vision-capable models
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<ImageAttachment>>,
    /// Tool calls echo for assistant messages (OpenAI format requires these for tool result pairing)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls_echo: Option<Vec<ToolCallEcho>>,
    /// Tool call ID for tool result messages (role="tool")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// An API key as a provider expects it: no key contains whitespace, and a
/// pasted one can carry a trailing newline or space that makes the provider
/// reject it. An empty key is no key.
pub fn clean_api_key(key: Option<String>) -> Option<String> {
    key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
}

fn deserialize_api_key<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(clean_api_key(Option::<String>::deserialize(deserializer)?))
}

/// The endpoint the settings "Test" button calls for an OpenAI-compatible
/// provider. OpenRouter serves `/models` to anyone, with or without a valid
/// key, so a test against it passed for a key the chat then saw rejected with
/// 401 "User not found"; `/key` describes the key and answers 401 when it is
/// not valid.
fn provider_test_path(provider_type: &AIProviderType) -> &'static str {
    match provider_type {
        AIProviderType::OpenRouter => "/key",
        _ => "/models",
    }
}

// AI Request from frontend
#[derive(Clone, Serialize, Deserialize)]
pub struct AIRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub provider_type: AIProviderType,
    pub model: String,
    #[serde(default, deserialize_with = "deserialize_api_key")]
    pub api_key: Option<String>,
    pub base_url: String,
    pub messages: Vec<ChatMessage>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    /// Tool definitions for native function calling (optional)
    pub tools: Option<Vec<AIToolDefinition>>,
    /// Tool results for multi-turn conversations (optional)
    pub tool_results: Option<Vec<AIToolResult>>,
    /// Extended thinking token budget (Anthropic only, enables thinking blocks)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget: Option<u32>,
    /// Top-P (nucleus) sampling parameter
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// Top-K sampling parameter
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    /// Gemini cached content name (e.g. "cachedContents/abc123")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_content: Option<String>,
    /// Enable provider web search (Kimi $web_search, Qwen enable_search)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_search: Option<bool>,
    /// Use the OpenAI Responses API for this foreground request. Honored only
    /// for the first-party OpenAI provider; compatible providers keep their
    /// own Chat Completions transports until they have dedicated adapters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_responses_api: Option<bool>,
}

impl std::fmt::Debug for AIRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AIRequest")
            .field("provider_type", &self.provider_type)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl Drop for AIRequest {
    fn drop(&mut self) {
        if let Some(key) = &mut self.api_key {
            use zeroize::Zeroize;
            key.zeroize();
        }
    }
}

// AI Response to frontend
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AIResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_turn: Option<crate::ai_native::NativeTurn>,
    pub content: String,
    pub model: String,
    pub tokens_used: Option<u32>,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub finish_reason: Option<String>,
    /// Native tool calls from providers that support function calling
    pub tool_calls: Option<Vec<AIToolCall>>,
    /// Anthropic prompt caching: tokens written to cache
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u32>,
    /// Anthropic prompt caching: tokens read from cache
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u32>,
}

/// Tool definition sent to AI providers that support native function calling
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AIToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Tool call returned by AI provider
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AIToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// Tool result to send back to the AI for multi-turn tool use
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AIToolResult {
    pub tool_call_id: String,
    pub content: String,
}

/// Helper methods for provider-specific message serialization (vision support)
impl ChatMessage {
    /// OpenAI-compatible content: string or array with image_url blocks
    pub fn to_openai_content(&self) -> serde_json::Value {
        match &self.images {
            Some(images) if !images.is_empty() => {
                let mut parts = vec![serde_json::json!({"type": "text", "text": self.content})];
                for img in images {
                    parts.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{};base64,{}", img.media_type, img.data)
                        }
                    }));
                }
                serde_json::Value::Array(parts)
            }
            _ => serde_json::Value::String(self.content.clone()),
        }
    }

    /// Anthropic content: string or array with image + text blocks
    pub fn to_anthropic_content(&self) -> serde_json::Value {
        match &self.images {
            Some(images) if !images.is_empty() => {
                let mut blocks: Vec<serde_json::Value> = images
                    .iter()
                    .map(|img| {
                        serde_json::json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": img.media_type,
                                "data": img.data,
                            }
                        })
                    })
                    .collect();
                blocks.push(serde_json::json!({"type": "text", "text": self.content}));
                serde_json::Value::Array(blocks)
            }
            _ => serde_json::Value::String(self.content.clone()),
        }
    }

    /// Gemini parts: text + inlineData parts
    pub fn to_gemini_parts(&self) -> Vec<serde_json::Value> {
        let mut parts = vec![serde_json::json!({"text": self.content})];
        if let Some(images) = &self.images {
            for img in images {
                parts.push(serde_json::json!({
                    "inlineData": {
                        "mimeType": img.media_type,
                        "data": img.data,
                    }
                }));
            }
        }
        parts
    }

    /// Ollama message: content + optional images array
    pub fn to_ollama_json(&self) -> serde_json::Value {
        let mut msg = serde_json::json!({"role": self.role, "content": self.content});
        if let Some(images) = &self.images {
            if !images.is_empty() {
                let b64_list: Vec<&str> = images.iter().map(|img| img.data.as_str()).collect();
                msg["images"] = serde_json::json!(b64_list);
            }
        }
        msg
    }
}

// Error type
#[derive(Debug, thiserror::Error)]
pub enum AIError {
    #[error("HTTP request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("API error: {0}")]
    Api(String),
    #[error("Missing API key")]
    MissingApiKey,
    #[error("Invalid response: {0}")]
    InvalidResponse(String),
}

impl AIError {
    /// The same error with nothing of `key` in its words.
    fn without_key(self, key: Option<&str>) -> Self {
        let clean = |text: String| provider_error_text(&text, key, usize::MAX);
        match self {
            Self::Api(text) => Self::Api(clean(text)),
            Self::InvalidResponse(text) => Self::InvalidResponse(clean(text)),
            other => other,
        }
    }
}

impl Serialize for AIError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&sanitize_error_message(&self.to_string()))
    }
}

fn ai_reply_too_large_error(limit: usize) -> AIError {
    AIError::InvalidResponse(format!(
        "AI server reply exceeded the maximum allowed size of {limit} bytes"
    ))
}

/// Incremental UTF-8 and line reader for an Ollama pull stream. Keeps only an
/// incomplete character suffix (at most 3 bytes) between chunks, refuses
/// permanently invalid UTF-8 at once, and counts pending bytes in the open line.
#[derive(Default)]
struct PullLineDecoder {
    buffer: String,
    pending: Vec<u8>,
}

impl PullLineDecoder {
    fn push(&mut self, bytes: &[u8], max_line_bytes: usize) -> Result<Vec<String>, String> {
        self.pending.extend_from_slice(bytes);
        match std::str::from_utf8(&self.pending) {
            Ok(text) => {
                self.buffer.push_str(text);
                self.pending.clear();
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if error.error_len().is_some() {
                    self.pending.clear();
                    return Err("Ollama pull stream contains invalid UTF-8".into());
                }
                let valid = std::str::from_utf8(&self.pending[..valid_up_to])
                    .map_err(|_| "Ollama pull stream contains invalid UTF-8".to_string())?;
                self.buffer.push_str(valid);
                self.pending.drain(..valid_up_to);
            }
        }
        self.take_lines(max_line_bytes)
    }

    /// Drain complete lines without their `\n` or `\r\n` delimiter and check
    /// the unterminated tail plus any pending incomplete UTF-8 bytes.
    fn take_lines(&mut self, max_line_bytes: usize) -> Result<Vec<String>, String> {
        let limit_error = || {
            format!(
                "AI server reply exceeded the maximum allowed size of {max_line_bytes} bytes per line"
            )
        };
        let mut lines = Vec::new();
        while let Some(end) = self.buffer.find('\n') {
            let raw = &self.buffer[..end];
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if line.len() > max_line_bytes {
                self.pending.clear();
                self.buffer.clear();
                return Err(limit_error());
            }
            lines.push(line.to_string());
            self.buffer.drain(..=end);
        }
        let tail = if self.pending.is_empty() {
            self.buffer.strip_suffix('\r').unwrap_or(&self.buffer)
        } else {
            self.buffer.as_str()
        };
        if tail.len().saturating_add(self.pending.len()) > max_line_bytes {
            self.pending.clear();
            self.buffer.clear();
            return Err(limit_error());
        }
        Ok(lines)
    }

    fn finish(&self) -> Result<&str, String> {
        if !self.pending.is_empty() {
            return Err("Ollama pull stream ended with an incomplete UTF-8 character".into());
        }
        Ok(&self.buffer)
    }
}

/// Read an AI HTTP response body in chunks, refusing as soon as more than
/// `limit` bytes would be kept. An over-cap `Content-Length` is refused before
/// any body byte is read; dropping `response` on refusal aborts the transfer.
pub(crate) async fn read_response_bytes_bounded(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, AIError> {
    if let Some(length) = response.content_length() {
        if length > limit as u64 {
            return Err(ai_reply_too_large_error(limit));
        }
    }
    let initial = response
        .content_length()
        .unwrap_or(0)
        .min(limit as u64)
        .min(64 * 1024) as usize;
    let mut body = Vec::with_capacity(initial);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| AIError::Request(error.without_url()))?
    {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(ai_reply_too_large_error(limit));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(crate) async fn read_response_text_bounded(
    response: reqwest::Response,
    limit: usize,
) -> Result<String, AIError> {
    let content_type = response.headers().get(http::header::CONTENT_TYPE).cloned();
    let bytes = read_response_bytes_bounded(response, limit).await?;
    // Decode with reqwest's own text decoder on an in-memory response: no second
    // HTTP request, full charset/BOM/quoted-parameter parity, byte cap already met.
    let mut builder = http::Response::builder();
    if let Some(value) = content_type {
        builder = builder.header(http::header::CONTENT_TYPE, value);
    }
    let in_memory = builder
        .body(bytes)
        .map_err(|e| AIError::InvalidResponse(format!("Invalid response header: {e}")))?;
    reqwest::Response::from(in_memory)
        .text()
        .await
        .map_err(|e| AIError::Request(e.without_url()))
}

pub(crate) async fn read_response_json_bounded<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    limit: usize,
) -> Result<T, AIError> {
    let bytes = read_response_bytes_bounded(response, limit).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| AIError::InvalidResponse(format!("JSON parse error: {e}")))
}

/// Total wire bytes of one streamed reply, refused once `limit` is passed.
/// Bytes already drained from the line buffer still count, so an endless run
/// of small events or keepalives cannot fill RAM or run on unnoticed.
pub(crate) struct StreamReplyBudget {
    limit: usize,
    used: usize,
}

impl StreamReplyBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self { limit, used: 0 }
    }

    /// Refuses an over-limit `Content-Length` from the headers, before any body
    /// byte is awaited on a stream client that has no total read timeout.
    pub(crate) fn from_response(
        response: &reqwest::Response,
        limit: usize,
    ) -> Result<Self, AIError> {
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(ai_reply_too_large_error(limit));
        }
        Ok(Self::new(limit))
    }

    pub(crate) fn add(&mut self, chunk_bytes: usize) -> Result<(), AIError> {
        self.used = self.used.saturating_add(chunk_bytes);
        if self.used > self.limit {
            return Err(ai_reply_too_large_error(self.limit));
        }
        Ok(())
    }
}

// Google Gemini
mod gemini {
    use super::*;

    #[derive(Serialize)]
    pub struct GeminiRequest {
        pub contents: Vec<serde_json::Value>,
        #[serde(rename = "generationConfig", skip_serializing_if = "Option::is_none")]
        pub generation_config: Option<GeminiGenerationConfig>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub tools: Option<Vec<GeminiToolConfig>>,
        #[serde(rename = "systemInstruction", skip_serializing_if = "Option::is_none")]
        pub system_instruction: Option<serde_json::Value>,
        #[serde(rename = "cachedContent", skip_serializing_if = "Option::is_none")]
        pub cached_content: Option<String>,
    }

    #[derive(Serialize)]
    pub struct GeminiToolConfig {
        #[serde(rename = "functionDeclarations")]
        pub function_declarations: Vec<GeminiFunctionDeclaration>,
    }

    #[derive(Serialize)]
    pub struct GeminiFunctionDeclaration {
        pub name: String,
        pub description: String,
        pub parameters: serde_json::Value,
    }

    #[derive(Serialize)]
    pub struct GeminiGenerationConfig {
        #[serde(rename = "maxOutputTokens", skip_serializing_if = "Option::is_none")]
        pub max_output_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub temperature: Option<f64>,
        #[serde(rename = "topP", skip_serializing_if = "Option::is_none")]
        pub top_p: Option<f64>,
        #[serde(rename = "topK", skip_serializing_if = "Option::is_none")]
        pub top_k: Option<u32>,
        #[serde(rename = "thinkingConfig", skip_serializing_if = "Option::is_none")]
        pub thinking_config: Option<serde_json::Value>,
    }

    #[derive(Deserialize)]
    pub struct GeminiResponse {
        pub candidates: Option<Vec<GeminiCandidate>>,
        pub error: Option<GeminiError>,
        #[serde(rename = "usageMetadata")]
        pub usage_metadata: Option<GeminiUsageMetadata>,
    }

    #[derive(Deserialize)]
    pub struct GeminiUsageMetadata {
        #[serde(rename = "promptTokenCount")]
        pub prompt_token_count: Option<u32>,
        #[serde(rename = "candidatesTokenCount")]
        pub candidates_token_count: Option<u32>,
        #[serde(rename = "totalTokenCount")]
        pub total_token_count: Option<u32>,
    }

    #[derive(Deserialize)]
    pub struct GeminiCandidate {
        pub content: GeminiContentResponse,
        #[serde(rename = "finishReason")]
        pub finish_reason: Option<String>,
    }

    #[derive(Deserialize)]
    pub struct GeminiContentResponse {
        pub parts: Vec<GeminiPartResponse>,
    }

    #[derive(Deserialize)]
    pub struct GeminiPartResponse {
        pub text: Option<String>,
        #[serde(rename = "executableCode")]
        pub executable_code: Option<GeminiExecutableCode>,
        #[serde(rename = "codeExecutionResult")]
        pub code_execution_result: Option<GeminiCodeExecutionResult>,
    }

    #[derive(Deserialize)]
    pub struct GeminiExecutableCode {
        pub language: Option<String>,
        pub code: Option<String>,
    }

    #[derive(Deserialize)]
    pub struct GeminiCodeExecutionResult {
        pub outcome: Option<String>,
        pub output: Option<String>,
    }

    #[derive(Deserialize)]
    pub struct GeminiError {
        pub message: String,
    }

    pub async fn call(client: &Client, request: &AIRequest) -> Result<AIResponse, AIError> {
        let api_key = request.api_key.as_ref().ok_or(AIError::MissingApiKey)?;

        // SEC-05: pass the Gemini API key in the `x-goog-api-key` header rather
        // than the URL `key=` query parameter so it never appears in a reflected
        // URL inside an error Display. Sanitization remains as a backstop.
        let url = format!(
            "{}/models/{}:generateContent",
            request.base_url, request.model
        );

        let gemini_tools = request.tools.as_ref().map(|tools| {
            vec![GeminiToolConfig {
                function_declarations: tools
                    .iter()
                    .map(|t| GeminiFunctionDeclaration {
                        name: t.name.clone(),
                        description: t.description.clone(),
                        parameters: t.parameters.clone(),
                    })
                    .collect(),
            }]
        });

        // Extract system message for system_instruction (if not using cached_content)
        let has_cache = request.cached_content.is_some();
        let system_instruction = if has_cache {
            None
        } else {
            request
                .messages
                .iter()
                .find(|m| m.role == "system")
                .map(|m| {
                    serde_json::json!({
                        "parts": [{ "text": m.content }]
                    })
                })
        };

        let gemini_request = GeminiRequest {
            contents: crate::ai_native::gemini_contents(request)?,
            generation_config: Some(GeminiGenerationConfig {
                max_output_tokens: request.max_tokens,
                temperature: request.temperature,
                top_p: request.top_p,
                top_k: request.top_k,
                thinking_config: request
                    .thinking_budget
                    .filter(|b| *b > 0)
                    .map(|budget| serde_json::json!({ "thinkingBudget": budget })),
            }),
            tools: gemini_tools,
            system_instruction,
            cached_content: request.cached_content.clone(),
        };

        let response = client
            .post(&url)
            .header("x-goog-api-key", api_key)
            .json(&gemini_request)
            .send()
            .await?;

        let status = response.status();
        let limit = if status.is_success() {
            MAX_JSON_BODY_BYTES
        } else {
            MAX_ERROR_BODY_BYTES
        };
        let mut body: serde_json::Value = read_response_json_bounded(response, limit).await?;
        let gemini_response = GeminiResponse::deserialize(&body)
            .map_err(|e| AIError::InvalidResponse(e.to_string()))?;

        if let Some(error) = gemini_response.error {
            return Err(AIError::Api(error.message));
        }

        let candidate = gemini_response
            .candidates
            .and_then(|c| c.into_iter().next())
            .ok_or_else(|| AIError::InvalidResponse("No candidates in response".to_string()))?;

        // Extract text parts + executable code + code execution results
        let mut content_parts: Vec<String> = Vec::new();
        for part in &candidate.content.parts {
            if let Some(text) = &part.text {
                content_parts.push(text.clone());
            }
            if let Some(exec_code) = &part.executable_code {
                let lang = exec_code
                    .language
                    .as_deref()
                    .unwrap_or("python")
                    .to_lowercase();
                let code = exec_code.code.as_deref().unwrap_or("");
                content_parts.push(format!("\n```{}\n{}\n```\n", lang, code));
            }
            if let Some(exec_result) = &part.code_execution_result {
                let outcome = exec_result.outcome.as_deref().unwrap_or("OUTCOME_UNKNOWN");
                let output = exec_result.output.as_deref().unwrap_or("");
                content_parts.push(format!(
                    "\n**Execution Output** ({}):\n```\n{}\n```\n",
                    outcome, output
                ));
            }
        }
        let content = content_parts.join("");

        let parts = match body.pointer_mut("/candidates/0/content/parts") {
            Some(serde_json::Value::Array(parts)) => std::mem::take(parts),
            _ => Vec::new(),
        };
        let (tool_calls, native_turn) = crate::ai_native::gemini_turn(request, parts);

        let (input_tokens, output_tokens, total_tokens) = match &gemini_response.usage_metadata {
            Some(u) => (
                u.prompt_token_count,
                u.candidates_token_count,
                u.total_token_count,
            ),
            None => (None, None, None),
        };

        Ok(AIResponse {
            native_turn,
            content: if content.is_empty() {
                String::new()
            } else {
                content
            },
            model: request.model.clone(),
            tokens_used: total_tokens,
            input_tokens,
            output_tokens,
            finish_reason: candidate.finish_reason,
            tool_calls,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
        })
    }
}

// OpenAI Compatible (OpenAI, xAI, OpenRouter, Ollama)
mod openai_compat {
    use super::*;

    #[derive(Serialize)]
    pub struct OpenAIRequest {
        pub model: String,
        pub messages: Vec<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub max_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub temperature: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub tools: Option<Vec<OpenAITool>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub top_p: Option<f64>,
    }

    #[derive(Serialize)]
    pub struct OpenAITool {
        #[serde(rename = "type")]
        pub tool_type: String,
        pub function: OpenAIFunction,
    }

    #[derive(Serialize)]
    pub struct OpenAIFunction {
        pub name: String,
        pub description: String,
        pub parameters: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub strict: Option<bool>,
    }

    #[derive(Deserialize)]
    pub struct OpenAIResponse {
        pub choices: Option<Vec<OpenAIChoice>>,
        pub error: Option<OpenAIError>,
        pub usage: Option<OpenAIUsage>,
    }

    #[derive(Deserialize)]
    pub struct OpenAIChoice {
        pub message: OpenAIMessageResponse,
        pub finish_reason: Option<String>,
    }

    #[derive(Deserialize)]
    pub struct OpenAIMessageResponse {
        pub content: Option<String>,
        pub tool_calls: Option<Vec<OpenAIToolCallResponse>>,
    }

    #[derive(Deserialize)]
    pub struct OpenAIToolCallResponse {
        #[serde(default)]
        pub id: String,
        pub function: OpenAIFunctionCallResponse,
    }

    #[derive(Deserialize)]
    pub struct OpenAIFunctionCallResponse {
        pub name: String,
        #[serde(default)]
        pub arguments: serde_json::Value,
    }

    #[derive(Deserialize)]
    pub struct OpenAIError {
        pub message: String,
    }

    #[derive(Deserialize)]
    pub struct OpenAIUsage {
        pub total_tokens: Option<u32>,
        pub prompt_tokens: Option<u32>,
        pub completion_tokens: Option<u32>,
    }

    pub async fn call(
        client: &Client,
        request: &AIRequest,
        endpoint: &str,
    ) -> Result<AIResponse, AIError> {
        let url = format!("{}{}", request.base_url.trim_end_matches('/'), endpoint);

        let mut headers = reqwest::header::HeaderMap::new();

        if let Some(api_key) = &request.api_key {
            let val = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", api_key))
                .map_err(|e| {
                    AIError::InvalidResponse(format!("Invalid API key for header: {}", e))
                })?;
            headers.insert(reqwest::header::AUTHORIZATION, val);
        }

        // OpenRouter requires additional headers
        if request.provider_type == AIProviderType::OpenRouter {
            headers.insert(
                "HTTP-Referer",
                reqwest::header::HeaderValue::from_static("https://aeroftp.app"),
            );
            headers.insert(
                "X-Title",
                reqwest::header::HeaderValue::from_static("AeroFTP"),
            );
        }

        // Convert tool definitions
        // For OpenAI, xAI, OpenRouter: enable structured outputs (strict: true + additionalProperties: false)
        let supports_strict = matches!(
            request.provider_type,
            AIProviderType::OpenAI | AIProviderType::Xai | AIProviderType::OpenRouter
        );
        let tools = request.tools.as_ref().map(|defs| {
            defs.iter()
                .map(|d| {
                    let mut params = d.parameters.clone();
                    if supports_strict {
                        if let Some(obj) = params.as_object_mut() {
                            obj.insert(
                                "additionalProperties".to_string(),
                                serde_json::json!(false),
                            );
                        }
                    }
                    OpenAITool {
                        tool_type: "function".to_string(),
                        function: OpenAIFunction {
                            name: d.name.clone(),
                            description: d.description.clone(),
                            parameters: params,
                            strict: if supports_strict { Some(true) } else { None },
                        },
                    }
                })
                .collect()
        });

        let openai_request = OpenAIRequest {
            model: request.model.clone(),
            messages: crate::ai_native::chat_messages(request)?,
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            tools,
            top_p: request.top_p,
        };

        // Convert to Value so we can inject reasoning_effort for o3
        let mut body = serde_json::to_value(&openai_request)
            .map_err(|e| AIError::InvalidResponse(format!("Failed to serialize request: {}", e)))?;

        // OpenAI o3/o3-mini thinking support: map budget to reasoning_effort levels
        if let Some(budget) = request.thinking_budget {
            if budget > 0 {
                let effort = if budget <= 5000 {
                    "low"
                } else if budget <= 20000 {
                    "medium"
                } else {
                    "high"
                };
                body["reasoning_effort"] = serde_json::json!(effort);
                // Reasoning models do not support temperature or top_p
                if let Some(o) = body.as_object_mut() {
                    o.remove("temperature");
                    o.remove("top_p");
                }
            }
        }

        // Qwen thinking mode: enable_thinking + thinking_budget parameters
        if matches!(request.provider_type, AIProviderType::Qwen) {
            if let Some(budget) = request.thinking_budget {
                if budget > 0 {
                    body["enable_thinking"] = serde_json::json!(true);
                    body["thinking_budget"] = serde_json::json!(budget);
                }
            }
        }

        // DeepSeek thinking mode: enable_thinking parameter
        // Response uses reasoning_content field (already parsed in stream_openai)
        if matches!(request.provider_type, AIProviderType::DeepSeek) {
            if let Some(budget) = request.thinking_budget {
                if budget > 0 {
                    body["enable_thinking"] = serde_json::json!(true);
                }
            }
        }

        // Kimi web search: inject $web_search as builtin_function tool
        if matches!(request.provider_type, AIProviderType::Kimi)
            && request.web_search.unwrap_or(false)
        {
            let web_tool = serde_json::json!({
                "type": "builtin_function",
                "function": { "name": "$web_search" }
            });
            if let Some(tools_arr) = body["tools"].as_array_mut() {
                tools_arr.push(web_tool);
            } else {
                body["tools"] = serde_json::json!([web_tool]);
            }
        }

        // Kimi context caching: inject cache_id if provided
        if matches!(request.provider_type, AIProviderType::Kimi) {
            if let Some(ref cache_id) = request.cached_content {
                if !cache_id.is_empty() {
                    body["context"] = serde_json::json!({ "cache_id": cache_id });
                }
            }
        }

        // Qwen web search: enable_search + search_options
        if matches!(request.provider_type, AIProviderType::Qwen)
            && request.web_search.unwrap_or(false)
        {
            body["enable_search"] = serde_json::json!(true);
            body["search_options"] = serde_json::json!({
                "search_strategy": "pro"
            });
        }

        // DeepSeek prefix completion: add prefix:true to last assistant message
        if matches!(request.provider_type, AIProviderType::DeepSeek) {
            if let Some(msgs) = body["messages"].as_array_mut() {
                if let Some(last) = msgs.last_mut() {
                    if last.get("role").and_then(|r| r.as_str()) == Some("assistant") {
                        if let Some(obj) = last.as_object_mut() {
                            obj.insert("prefix".to_string(), serde_json::json!(true));
                        }
                    }
                }
            }
        }

        let (status, body) = match post_openai_chat(client, &url, headers, body).await? {
            Ok(response) => (
                response.status(),
                read_response_text_bounded(response, MAX_JSON_BODY_BYTES).await?,
            ),
            Err(refusal) => refusal,
        };

        if !status.is_success() {
            // Try to extract error message from JSON body
            if let Ok(err_resp) = serde_json::from_str::<OpenAIResponse>(&body) {
                if let Some(error) = err_resp.error {
                    return Err(AIError::Api(format!("[{}] {}", status, error.message)));
                }
            }
            return Err(AIError::Api(format!(
                "HTTP {}: {}",
                status,
                provider_error_text(&body, request.api_key.as_deref(), 500)
            )));
        }

        let unreadable = |e: serde_json::Error| {
            AIError::InvalidResponse(format!(
                "JSON parse error: {}: body: {}",
                e,
                provider_error_text(&body, request.api_key.as_deref(), 200)
            ))
        };
        let mut whole: serde_json::Value = serde_json::from_str(&body).map_err(unreadable)?;
        // A call that says nothing lacks the fields the others must have.
        let calls = whole.pointer_mut("/choices/0/message/tool_calls");
        if let Some(calls) = calls.and_then(serde_json::Value::as_array_mut) {
            calls.retain(|call| !crate::ai_native::empty_call(call));
        }
        let openai_response = OpenAIResponse::deserialize(&whole).map_err(unreadable)?;

        if let Some(error) = openai_response.error {
            return Err(AIError::Api(error.message));
        }

        let choice = openai_response
            .choices
            .and_then(|c| c.into_iter().next())
            .ok_or_else(|| AIError::InvalidResponse("No choices in response".to_string()))?;

        // Parse native tool calls if present
        let mut tool_calls = choice
            .message
            .tool_calls
            .map(|calls| {
                calls
                    .into_iter()
                    .map(|call| {
                        let (name, sent) = (call.function.name, call.function.arguments);
                        let raw = crate::ai_native::arguments_text(&name, "", &sent)?;
                        crate::ai_native::whole_arguments(&name, &raw).map(|arguments| AIToolCall {
                            id: call.id,
                            name,
                            arguments,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .map_err(AIError::InvalidResponse)?;
        let mut turn = crate::ai_native::ChatTurn::default();
        turn.add_whole(&whole["choices"][0]["message"]);

        Ok(AIResponse {
            native_turn: turn.finish(request, tool_calls.as_mut()),
            content: choice.message.content.unwrap_or_default(),
            model: request.model.clone(),
            tokens_used: openai_response.usage.as_ref().and_then(|u| u.total_tokens),
            input_tokens: openai_response.usage.as_ref().and_then(|u| u.prompt_tokens),
            output_tokens: openai_response
                .usage
                .as_ref()
                .and_then(|u| u.completion_tokens),
            finish_reason: choice.finish_reason,
            tool_calls,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
        })
    }
}

// Anthropic Claude
mod anthropic {
    use super::*;

    #[derive(Serialize)]
    pub struct AnthropicRequest {
        pub model: String,
        pub messages: Vec<serde_json::Value>,
        pub max_tokens: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub temperature: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub tools: Option<Vec<AnthropicToolDef>>,
    }

    #[derive(Serialize)]
    pub struct AnthropicToolDef {
        pub name: String,
        pub description: String,
        pub input_schema: serde_json::Value,
    }

    #[derive(Deserialize)]
    pub struct AnthropicResponse {
        pub content: Option<Vec<AnthropicContent>>,
        pub error: Option<AnthropicError>,
        pub stop_reason: Option<String>,
        pub usage: Option<AnthropicUsage>,
    }

    #[derive(Deserialize)]
    pub struct AnthropicContent {
        pub text: Option<String>,
        #[serde(rename = "type")]
        pub content_type: Option<String>,
        /// For tool_use blocks
        pub id: Option<String>,
        pub name: Option<String>,
        pub input: Option<serde_json::Value>,
    }

    #[derive(Deserialize)]
    pub struct AnthropicError {
        pub message: String,
    }

    #[derive(Deserialize)]
    pub struct AnthropicUsage {
        pub input_tokens: Option<u32>,
        pub output_tokens: Option<u32>,
        pub cache_creation_input_tokens: Option<u32>,
        pub cache_read_input_tokens: Option<u32>,
    }

    pub async fn call(client: &Client, request: &AIRequest) -> Result<AIResponse, AIError> {
        let api_key = request.api_key.as_ref().ok_or(AIError::MissingApiKey)?;

        let url = crate::ai::anthropic_messages_url(&request.base_url);

        // Convert tool definitions for Anthropic format
        let tools = request.tools.as_ref().map(|defs| {
            defs.iter()
                .map(|d| AnthropicToolDef {
                    name: d.name.clone(),
                    description: d.description.clone(),
                    input_schema: d.parameters.clone(),
                })
                .collect()
        });

        // Extract system message and separate from conversation messages
        // Anthropic requires system as a top-level parameter, not in messages array
        let system_text: Option<String> = request
            .messages
            .iter()
            .find(|m| m.role == "system")
            .map(|m| m.content.clone());

        let anthropic_request = AnthropicRequest {
            model: request.model.clone(),
            messages: crate::ai_native::anthropic_messages(request)?,
            max_tokens: request.max_tokens.unwrap_or(4096),
            temperature: request.temperature,
            tools,
        };

        // Convert to Value so we can inject thinking config and system prompt with cache_control
        let mut body = serde_json::to_value(&anthropic_request)
            .map_err(|e| AIError::InvalidResponse(format!("Failed to serialize request: {}", e)))?;

        // Set system prompt as top-level parameter with cache_control for prompt caching
        if let Some(sys) = &system_text {
            body["system"] = serde_json::json!([{
                "type": "text",
                "text": sys,
                "cache_control": { "type": "ephemeral" }
            }]);
        }

        // Tool caching: cache_control on last tool definition caches the entire tools array
        if let Some(tools_arr) = body["tools"].as_array_mut() {
            if let Some(last_tool) = tools_arr.last_mut() {
                last_tool["cache_control"] = serde_json::json!({ "type": "ephemeral" });
            }
        }

        // Multi-turn caching: cache_control on last user message caches the conversation history
        if let Some(messages) = body["messages"].as_array_mut() {
            if let Some(last_user) = messages.iter_mut().rev().find(|m| m["role"] == "user") {
                let is_string = last_user["content"].is_string();
                if is_string {
                    let text = last_user["content"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    last_user["content"] = serde_json::json!([{
                        "type": "text",
                        "text": text,
                        "cache_control": { "type": "ephemeral" }
                    }]);
                } else if let Some(blocks) = last_user["content"].as_array_mut() {
                    if let Some(last_block) = blocks.last_mut() {
                        last_block["cache_control"] = serde_json::json!({ "type": "ephemeral" });
                    }
                }
            }
        }

        // Extended thinking support: inject thinking config + force temperature 1.0
        if let Some(budget) = request.thinking_budget {
            if budget > 0 {
                body["thinking"] = serde_json::json!({
                    "type": "enabled",
                    "budget_tokens": budget
                });
                body["temperature"] = serde_json::json!(1.0);
            }
        }

        // Anthropic supports both top_p and top_k (skip when thinking is enabled)
        let thinking_enabled = request.thinking_budget.filter(|b| *b > 0).is_some();
        if !thinking_enabled {
            if let Some(top_p) = request.top_p {
                body["top_p"] = serde_json::json!(top_p);
            }
            if let Some(top_k) = request.top_k {
                body["top_k"] = serde_json::json!(top_k);
            }
        }

        let response = crate::ai::with_anthropic_auth(client.post(&url), api_key)
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await?;

        let status = response.status();
        let limit = if status.is_success() {
            MAX_JSON_BODY_BYTES
        } else {
            MAX_ERROR_BODY_BYTES
        };
        let mut whole: serde_json::Value = read_response_json_bounded(response, limit).await?;
        let blocks = whole["content"].as_array_mut().into_iter().flatten();
        for block in blocks.filter(|block| block["type"] == "tool_use") {
            crate::ai_native::claude_input(block, "").map_err(AIError::InvalidResponse)?;
        }
        let anthropic_response = AnthropicResponse::deserialize(&whole)
            .map_err(|e| AIError::InvalidResponse(format!("JSON parse error: {e}")))?;

        if let Some(error) = anthropic_response.error {
            return Err(AIError::Api(error.message));
        }

        let blocks = anthropic_response.content.as_ref();

        // Extract ALL text content blocks (not just the first)
        let content = blocks
            .map(|b| {
                b.iter()
                    .filter(|c| {
                        c.content_type.as_deref() == Some("text") || c.content_type.is_none()
                    })
                    .filter_map(|c| c.text.as_ref())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default();

        // Extract tool_use blocks
        let tool_calls: Option<Vec<AIToolCall>> = blocks.and_then(|b| {
            let calls: Vec<AIToolCall> = b
                .iter()
                .filter(|c| c.content_type.as_deref() == Some("tool_use"))
                .filter_map(|c| {
                    Some(AIToolCall {
                        id: c.id.clone()?,
                        name: c.name.clone()?,
                        arguments: c.input.clone().unwrap_or(serde_json::json!({})),
                    })
                })
                .collect();
            if calls.is_empty() {
                None
            } else {
                Some(calls)
            }
        });

        let input_tokens = anthropic_response
            .usage
            .as_ref()
            .and_then(|u| u.input_tokens);
        let output_tokens = anthropic_response
            .usage
            .as_ref()
            .and_then(|u| u.output_tokens);
        let cache_creation = anthropic_response
            .usage
            .as_ref()
            .and_then(|u| u.cache_creation_input_tokens);
        let cache_read = anthropic_response
            .usage
            .as_ref()
            .and_then(|u| u.cache_read_input_tokens);
        let total = match (input_tokens, output_tokens) {
            (Some(i), Some(o)) => Some(i + o),
            _ => None,
        };

        let native_turn = match whole["content"].take() {
            serde_json::Value::Array(blocks) => crate::ai_native::claude_turn(request, blocks),
            _ => None,
        };

        Ok(AIResponse {
            native_turn,
            content,
            model: request.model.clone(),
            tokens_used: total,
            input_tokens,
            output_tokens,
            finish_reason: anthropic_response.stop_reason,
            tool_calls,
            cache_creation_input_tokens: cache_creation,
            cache_read_input_tokens: cache_read,
        })
    }
}

/// Reject unsafe Bedrock endpoints before constructing credentialed requests.
pub(crate) fn validate_provider_endpoint(
    provider_type: &AIProviderType,
    base_url: &str,
) -> Result<(), AIError> {
    let message = match provider_type {
        AIProviderType::Bedrock => {
            "Amazon Bedrock requires an HTTPS endpoint without URL credentials"
        }
        AIProviderType::Neon => {
            "Neon AI Gateway requires the HTTPS endpoint of your branch, without URL credentials: copy NEON_AI_GATEWAY_BASE_URL from the Neon Console"
        }
        _ => return Ok(()),
    };
    let invalid = || AIError::Api(message.into());
    let url = reqwest::Url::parse(base_url).map_err(|_| invalid())?;
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid());
    }
    if url.scheme() == "https" {
        return Ok(());
    }
    // Plaintext is available only to in-process fixtures, never production.
    #[cfg(test)]
    if url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]")) {
        return Ok(());
    }
    Err(invalid())
}

/// The base URL requests are built on. Neon shows the bare branch host, while
/// its OpenAI-compatible API lives under `/v1`: a host pasted as shown works.
pub(crate) fn provider_base_url(provider_type: &AIProviderType, base_url: &str) -> String {
    if *provider_type != AIProviderType::Neon {
        return base_url.to_string();
    }
    let base = base_url.trim().trim_end_matches('/');
    match reqwest::Url::parse(base) {
        Ok(url) if url.path() == "/" && url.query().is_none() => format!("{base}/v1"),
        _ => base.to_string(),
    }
}

/// An address as written in two places, made equal: the case of the host, a last
/// slash, the names of this computer, the `/v1` of Neon, and nothing for the
/// usual Ollama. Only to compare: a key goes to the address as it was saved.
pub fn address_to_compare(provider_type: &AIProviderType, address: &str) -> String {
    let address = match address.trim() {
        "" if *provider_type == AIProviderType::Ollama => "http://localhost:11434",
        address => address,
    };
    let Ok(mut url) = reqwest::Url::parse(&provider_base_url(provider_type, address)) else {
        return address.trim_end_matches('/').to_string();
    };
    if matches!(url.host_str(), Some("localhost" | "[::1]")) {
        let _ = url.set_host(Some("127.0.0.1"));
    }
    String::from(url).trim_end_matches('/').to_string()
}

/// What an error is about: the parameter it names, else the words of the
/// provider behind a router, else its message. The rest of a JSON body can repeat
/// the whole request. Text that is not JSON is read whole.
fn refused_field(error: &str) -> String {
    let Ok(body) = serde_json::from_str::<serde_json::Value>(error) else {
        return error.to_string();
    };
    let body = body.get(0).unwrap_or(&body);
    let detail = body.get("error").unwrap_or(body);
    let said = |value: &serde_json::Value| match value {
        serde_json::Value::Null => None,
        serde_json::Value::String(text) => {
            Some(text.clone()).filter(|text| !text.trim().is_empty())
        }
        other => Some(other.to_string()),
    };
    said(&detail["param"])
        // OpenRouter and Kilo: the message is only "Provider returned error".
        .or_else(|| said(&detail["metadata"]["raw"]).map(|raw| refused_field(&raw)))
        .or_else(|| said(&detail["message"]))
        .or_else(|| said(&detail["detail"]))
        .unwrap_or_else(|| detail.to_string())
}

/// Some models accept only their own sampling values and answer 400 to any
/// other. Drops the sampling fields when that is what the provider refused, so
/// the caller sends the request once more with the model's defaults.
pub(crate) fn drop_refused_sampling(
    status: reqwest::StatusCode,
    error: &str,
    body: &mut serde_json::Value,
) -> bool {
    if status != reqwest::StatusCode::BAD_REQUEST {
        return false;
    }
    let refused = refused_field(error);
    if !["temperature", "top_p"].iter().any(|f| refused.contains(f)) {
        return false;
    }
    let Some(fields) = body.as_object_mut() else {
        return false;
    };
    let temperature = fields.remove("temperature").is_some();
    let top_p = fields.remove("top_p").is_some();
    temperature || top_p
}

/// Posts a chat request. When the provider refuses the sampling fields it goes
/// out once more without them, and never a third time: there is nothing left to
/// drop. The inner `Err` is the final refusal, status and text.
pub(crate) async fn post_openai_chat(
    client: &reqwest::Client,
    url: &str,
    headers: reqwest::header::HeaderMap,
    mut body: serde_json::Value,
) -> Result<Result<reqwest::Response, (reqwest::StatusCode, String)>, reqwest::Error> {
    loop {
        let response = client
            .post(url)
            .headers(headers.clone())
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(Ok(response));
        }
        let error = match read_response_text_bounded(response, MAX_ERROR_BODY_BYTES).await {
            Ok(error) => error,
            Err(error) => return Ok(Err((status, error.to_string()))),
        };
        if !drop_refused_sampling(status, &error, &mut body) {
            return Ok(Err((status, error)));
        }
    }
}

// Main AI call function
pub async fn call_ai(request: AIRequest) -> Result<AIResponse, AIError> {
    let key = request.api_key.clone();
    call_provider(request)
        .await
        .map_err(|error| error.without_key(key.as_deref()))
}

async fn call_provider(mut request: AIRequest) -> Result<AIResponse, AIError> {
    let mut answer = call_adapter(&mut request).await?;
    let cut = crate::ai_native::cut_short(answer.finish_reason.as_deref());
    answer.tool_calls =
        crate::ai_native::uncut_calls(cut, answer.tool_calls).map_err(AIError::InvalidResponse)?;
    crate::ai_native::fits_history(
        &request,
        answer.native_turn.as_ref(),
        answer.tool_calls.as_ref(),
    )?;
    Ok(answer)
}

async fn call_adapter(request: &mut AIRequest) -> Result<AIResponse, AIError> {
    // Clamp top_p to [0.0, 1.0], top_k to [1, 500], and thinking_budget to [0, 128000]
    request.top_p = request.top_p.map(|v| v.clamp(0.0, 1.0));
    request.top_k = request.top_k.map(|v| v.clamp(1, 500));
    request.thinking_budget = request.thinking_budget.map(|v| v.clamp(0, 128_000));

    validate_provider_endpoint(&request.provider_type, &request.base_url)?;
    request.base_url = provider_base_url(&request.provider_type, &request.base_url);
    crate::ai_native::validate_history(request)?;
    let client = &*AI_REPLY_CLIENT;
    if crate::ai_native::modern_anthropic(request) || crate::ai_native::modern_chat(request) {
        return crate::ai_native::call(client, request).await;
    }

    match request.provider_type {
        AIProviderType::Google => gemini::call(client, request).await,
        AIProviderType::Anthropic => anthropic::call(client, request).await,
        AIProviderType::OpenAI if request.use_responses_api.unwrap_or(false) => {
            crate::openai_responses::call(client, request).await
        }
        AIProviderType::Ollama => crate::ai_ollama::call(client, request).await,
        // OpenAI-compatible providers: OpenAI, xAI, OpenRouter, Kimi, Qwen, DeepSeek, Custom
        _ => openai_compat::call(client, request, "/chat/completions").await,
    }
}

// Test provider connection
pub async fn test_provider(
    provider_type: AIProviderType,
    base_url: String,
    api_key: Option<String>,
    model: Option<String>,
) -> Result<bool, AIError> {
    validate_provider_endpoint(&provider_type, &base_url)?;
    let base_url = provider_base_url(&provider_type, &base_url);
    let client = &*AI_HTTP_CLIENT;
    let api_key = clean_api_key(api_key);

    match provider_type {
        AIProviderType::Bedrock => {
            let api_key = api_key.ok_or(AIError::MissingApiKey)?;
            let model = model.filter(|m| !m.trim().is_empty()).ok_or_else(|| {
                AIError::Api("Add an Amazon Bedrock model ID before testing the connection".into())
            })?;
            let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
            let response = client
                .post(&url)
                .bearer_auth(api_key)
                .json(&serde_json::json!({
                    "model": model,
                    "messages": [{"role": "user", "content": "Reply OK."}],
                    "max_tokens": 1
                }))
                .send()
                .await?;
            let status = response.status();
            if !status.is_success() {
                return Err(AIError::Api(format!(
                    "Amazon Bedrock returned HTTP {}; check the Region, API key, and model access",
                    status
                )));
            }
            Ok(true)
        }
        AIProviderType::Ollama => {
            // Just check if Ollama is running
            let url = format!("{}/api/tags", base_url);
            let response = client.get(&url).send().await?;
            Ok(response.status().is_success())
        }
        AIProviderType::Google => {
            // List models endpoint
            let api_key = api_key.ok_or(AIError::MissingApiKey)?;
            let url = format!("{}/models", base_url);
            let response = client
                .get(&url)
                .header("x-goog-api-key", api_key)
                .send()
                .await?;
            Ok(response.status().is_success())
        }
        AIProviderType::Anthropic => {
            // The model list is authenticated, so a bad key fails; Anthropic
            // reads the key from `x-api-key`, never from a Bearer header,
            // which is why the generic arm below rejected every key.
            let api_key = api_key.ok_or(AIError::MissingApiKey)?;
            let response =
                with_anthropic_auth(client.get(anthropic_models_url(&base_url)), &api_key)
                    .send()
                    .await?;
            Ok(response.status().is_success())
        }
        _ => {
            // OpenAI-compatible: an authenticated endpoint, so a bad key fails.
            let api_key = api_key.ok_or(AIError::MissingApiKey)?;
            let url = format!("{}{}", base_url, provider_test_path(&provider_type));
            let response = client
                .get(&url)
                .header("Authorization", format!("Bearer {}", api_key))
                .send()
                .await?;
            Ok(response.status().is_success())
        }
    }
}

/// Model ids a provider lists, without the ones that cannot run AeroAgent.
pub async fn list_models(
    provider_type: AIProviderType,
    base_url: String,
    api_key: Option<String>,
) -> Result<Vec<String>, AIError> {
    let entries = list_model_entries(&provider_type, &base_url, api_key).await?;
    let id = |entry: &serde_json::Value| entry["id"].as_str().map(str::to_string);
    Ok(entries
        .iter()
        .filter(|entry| !crate::ai_model_catalog::unfit_for_agent(&provider_type, entry))
        .filter_map(id)
        .collect())
}

/// The provider's own list, one JSON entry per model with a plain `id`.
pub(crate) async fn list_model_entries(
    provider_type: &AIProviderType,
    base_url: &str,
    api_key: Option<String>,
) -> Result<Vec<serde_json::Value>, AIError> {
    validate_provider_endpoint(provider_type, base_url)?;
    let base_url = provider_base_url(provider_type, base_url);
    let client = &*AI_HTTP_CLIENT;
    let api_key = clean_api_key(api_key);
    let key = || api_key.clone().ok_or(AIError::MissingApiKey);

    let request = match provider_type {
        AIProviderType::Bedrock if base_url.contains("bedrock-runtime.") => {
            return Err(AIError::Api(
                "Amazon Bedrock Runtime does not provide GET /models; add a model ID manually"
                    .into(),
            ))
        }
        AIProviderType::Ollama => client.get(format!("{base_url}/api/tags")),
        AIProviderType::Google => client
            .get(format!("{base_url}/models"))
            .query(&[("pageSize", "1000")])
            .header("x-goog-api-key", key()?),
        AIProviderType::Anthropic => {
            with_anthropic_auth(client.get(anthropic_models_url(&base_url)), &key()?)
        }
        _ => client
            .get(format!("{base_url}/models"))
            .header("Authorization", format!("Bearer {}", key()?)),
    };
    let response = request.send().await?;
    let status = response.status();
    if !status.is_success() {
        if *provider_type == AIProviderType::Ollama {
            return Err(AIError::Api("Ollama not reachable".to_string()));
        }
        let body = read_response_text_bounded(response, MAX_ERROR_BODY_BYTES)
            .await
            .map_err(|e| AIError::Api(format!("HTTP {status}: {e}")))?;
        return Err(AIError::Api(format!(
            "HTTP {}: {}",
            status,
            provider_error_text(&body, api_key.as_deref(), 200)
        )));
    }
    Ok(model_entries(
        provider_type,
        read_response_json_bounded(response, MAX_JSON_BODY_BYTES).await?,
    ))
}

fn model_entries(
    provider_type: &AIProviderType,
    mut body: serde_json::Value,
) -> Vec<serde_json::Value> {
    let named = matches!(
        provider_type,
        AIProviderType::Google | AIProviderType::Ollama
    );
    // Together answers with the bare array, everyone else wraps it.
    let list = if body.is_array() {
        body
    } else {
        // Not an index: indexing for writing panics on text, numbers and booleans.
        body.get_mut(if named { "models" } else { "data" })
            .map(serde_json::Value::take)
            .unwrap_or_default()
    };
    let serde_json::Value::Array(mut entries) = list else {
        return Vec::new();
    };
    if named {
        for entry in &mut entries {
            let id = entry["name"]
                .as_str()
                .map(|n| n.strip_prefix("models/").unwrap_or(n).to_string());
            if let (Some(id), Some(fields)) = (id, entry.as_object_mut()) {
                fields.insert("id".into(), id.into());
            }
        }
    }
    entries
}

/// Pull (download) an Ollama model with streaming progress events
#[tauri::command]
pub async fn ollama_pull_model(
    app_handle: tauri::AppHandle,
    base_url: String,
    model_name: String,
    stream_id: String,
) -> Result<(), String> {
    use futures_util::StreamExt;
    use tauri::Emitter;

    #[derive(Clone, Serialize)]
    struct PullProgress {
        status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        completed: Option<u64>,
        done: bool,
    }

    let event_name = format!("ollama-pull-{}", stream_id);
    let client = &*AI_STREAM_CLIENT;
    let url = format!("{}/api/pull", base_url);

    let response = client
        .post(&url)
        .json(&serde_json::json!({
            "name": model_name,
            "stream": true
        }))
        .send()
        .await
        .map_err(|e| format!("Failed to connect to Ollama: {}", e))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = read_response_text_bounded(response, MAX_ERROR_BODY_BYTES)
            .await
            .map_err(|e| format!("HTTP {}: {}", status, e))?;
        return Err(format!(
            "HTTP {}: {}",
            status,
            provider_error_text(&body, None, 500)
        ));
    }

    let mut stream = response.bytes_stream();
    let mut decoder = PullLineDecoder::default();

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("Stream error: {}", e))?;
        for line in decoder.push(&bytes, MAX_PULL_LINE_BYTES)? {
            if line.trim().is_empty() {
                continue;
            }

            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&line) {
                let status = parsed["status"].as_str().unwrap_or("").to_string();
                let total = parsed["total"].as_u64();
                let completed = parsed["completed"].as_u64();
                let is_done = status == "success";

                let _ = app_handle.emit(
                    &event_name,
                    PullProgress {
                        status,
                        total,
                        completed,
                        done: is_done,
                    },
                );
            }
        }
    }

    // Process remaining buffer after stream closes
    let remaining = decoder.finish()?;
    if !remaining.trim().is_empty() {
        let line = remaining.trim();
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(line) {
            let status = parsed["status"].as_str().unwrap_or("").to_string();
            let total = parsed["total"].as_u64();
            let completed = parsed["completed"].as_u64();
            let is_done = status == "success";

            let _ = app_handle.emit(
                &event_name,
                PullProgress {
                    status,
                    total,
                    completed,
                    done: is_done,
                },
            );
        }
    }

    Ok(())
}

/// Ollama running model info returned to frontend
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OllamaRunningModel {
    pub name: String,
    pub size: u64,
    pub vram_size: u64,
    pub expires_at: String,
}

/// List currently running Ollama models with GPU/VRAM info
#[tauri::command]
pub async fn ollama_list_running(base_url: String) -> Result<Vec<OllamaRunningModel>, String> {
    let client = &*AI_HTTP_CLIENT;
    let url = format!("{}/api/ps", base_url);

    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Failed to connect to Ollama: {}", e))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = read_response_text_bounded(response, MAX_ERROR_BODY_BYTES)
            .await
            .map_err(|e| format!("HTTP {}: {}", status, e))?;
        return Err(format!(
            "HTTP {}: {}",
            status,
            provider_error_text(&body, None, 500)
        ));
    }

    let bytes = read_response_bytes_bounded(response, MAX_JSON_BODY_BYTES)
        .await
        .map_err(|e| format!("Failed to read response: {}", e))?;
    let body: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("Failed to parse response: {}", e))?;

    let models = body["models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|m| OllamaRunningModel {
                    name: m["name"].as_str().unwrap_or("").to_string(),
                    size: m["size"].as_u64().unwrap_or(0),
                    vram_size: m["size_vram"].as_u64().unwrap_or(0),
                    expires_at: m["expires_at"].as_str().unwrap_or("").to_string(),
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(models)
}

#[cfg(test)]
mod authorization_tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct SharedCase {
        name: String,
        input: String,
        expected: String,
        #[serde(default)]
        group: Option<String>,
    }

    /// The `authorization` cases of the diagnostic redaction, which the
    /// frontend table and the log-tail table run too. This scrub marks a
    /// redaction `[REDACTED]` where they write `***REDACTED***`; the value that
    /// goes and the text around it are the same.
    fn authorization_cases() -> Vec<(String, String, String)> {
        let cases: Vec<SharedCase> =
            serde_json::from_str(include_str!("../../src/shared/redaction-cases.json"))
                .expect("redaction cases parse");
        let cases: Vec<_> = cases
            .into_iter()
            .filter(|case| case.group.as_deref() == Some("authorization"))
            .map(|case| {
                (
                    case.name,
                    case.input,
                    case.expected.replace("***REDACTED***", "[REDACTED]"),
                )
            })
            .collect();
        assert!(cases.len() >= 20, "{} authorization cases", cases.len());
        cases
    }

    #[test]
    fn an_authorization_header_in_an_error_loses_its_whole_value() {
        let wrong: Vec<String> = authorization_cases()
            .iter()
            .filter_map(|(name, input, expected)| {
                let got = sanitize_error_message(input);
                (&got != expected).then(|| format!("{name}: got {got:?}, want {expected:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_scrubbed_error_scrubs_to_itself() {
        let wrong: Vec<String> = authorization_cases()
            .iter()
            .filter_map(|(name, _, expected)| {
                let got = sanitize_error_message(expected);
                (&got != expected).then(|| format!("{name}: got {got:?}, want {expected:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn the_matrix_of_authorization_schemes_never_leaks_a_credential_into_an_error() {
        let probes = crate::authorization_redaction::matrix::authorization_probes();
        crate::authorization_redaction::matrix::assert_redacted(sanitize_error_message, &probes);
        for line in crate::authorization_redaction::matrix::unchanged_lines() {
            assert_eq!(sanitize_error_message(&line), line);
        }
    }

    /// A provider that reflects the request in its error body.
    #[test]
    fn a_reflected_request_header_does_not_carry_its_credential_into_an_error() {
        let body = "400 Bad Request: GET /x HTTP/1.1 authorization: Basic dXNlcjpwYXNz host: a.example.org";
        let message = sanitize_error_message(body);
        assert!(!message.contains("dXNlcjpwYXNz"), "{message}");
        assert!(message.contains("host: a.example.org"), "{message}");
    }
}

#[cfg(test)]
mod api_key_tests {
    use super::*;

    /// The cases of `aiChatToolOutcome.test.ts`: the password is in plain words,
    /// as a server that echoes it sends it.
    #[test]
    fn a_refused_sign_in_reaches_the_model_without_the_words_of_the_server() {
        for reason in [
            "530 Login incorrect: FIXTUREWORD",
            "Authentication failed: no user with FIXTUREWORD",
            "Failed to connect: Invalid response: [530] FIXTUREWORD is wrong",
            "HTTP/1.1 401 FIXTUREWORD",
            "upload failed (401): FIXTUREWORD",
            "SMTP error: 535 5.7.8 FIXTUREWORD",
            "HTTP 401, FIXTUREWORD",
        ] {
            let said = safe_tool_error(reason);
            assert!(said.contains("refused the sign-in"), "{reason}: {said}");
            assert!(!said.contains("FIXTUREWORD"), "{reason}: {said}");
        }
        for reason in [
            "Permission denied on /a",
            "550 /docs/401.txt: no such file",
            "src/a.ts:401:7 unexpected token",
            "a.ts(401,7): error TS1005",
            "Invalid response: [553] name not allowed",
            "copied 401 of 500 files, then the disk was full",
        ] {
            assert_eq!(safe_tool_error(reason), reason);
        }
        // Any other error still loses the keys in it.
        let key = "sk-Ab3dEf6hIj9kLm2nOp5qRs8t";
        assert_eq!(
            safe_tool_error(&format!("bad key {key}")),
            "bad key [REDACTED]"
        );
    }

    #[test]
    fn bare_provider_keys_are_redacted_from_error_text() {
        for key in [
            concat!("nt_live_", "Fake0fake_Fake1fake_Fake2fake_Fake3fake"),
            "nvapi-Ab3dEf6hIj9kLm2nOp5qRs8tUv1wXy4z_-Ab3dEf6hIj9kLm2nOp5",
            "xai-Ab3dEf6hIj9kLm2nOp5qRs8tUv1wXy4zAb3dEf6hIj9kLm2nOp5qRs8tUv1wXy4z",
            // The token of a GitHub App is made for the connection and kept nowhere.
            concat!("ghs_", "Fake0fakeFake1fakeFake2fakeFake3fake"),
            concat!("github_pat_", "Fake0fake_Fake1fake_Fake2fake"),
        ] {
            let message = sanitize_error_message(&format!("401: invalid key {key} for this model"));
            assert_eq!(message, "401: invalid key [REDACTED] for this model");
        }
        // Model names that merely start the same way are not keys.
        let names = "model xai-grok-4.7 on nvapi-docs, branch ghs_notes";
        assert_eq!(sanitize_error_message(names), names);
    }

    #[test]
    fn a_pasted_key_loses_the_whitespace_around_it() {
        assert_eq!(
            clean_api_key(Some("  sk-or-v1-abc \n".into())),
            Some("sk-or-v1-abc".into())
        );
        assert_eq!(clean_api_key(Some("   ".into())), None);
        assert_eq!(clean_api_key(None), None);
    }

    #[test]
    fn a_request_from_the_frontend_arrives_with_a_clean_key() {
        let json = r#"{"provider_type":"openrouter","model":"m","api_key":" sk-or-v1-abc ","base_url":"https://openrouter.ai/api/v1","messages":[],"max_tokens":null,"temperature":null}"#;
        let req: AIRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.api_key.as_deref(), Some("sk-or-v1-abc"));
        assert!(!format!("{req:?}").contains("sk-or-v1-abc"));
    }

    #[test]
    fn the_openrouter_test_checks_the_key_not_the_public_model_list() {
        // OpenRouter serves /models to anyone, key or not: a test against it
        // reported success for a key the chat then saw rejected with 401.
        assert_eq!(provider_test_path(&AIProviderType::OpenRouter), "/key");
        assert_eq!(provider_test_path(&AIProviderType::OpenAI), "/models");
    }

    #[test]
    fn a_neon_host_pasted_as_the_console_shows_it_gets_the_api_path() {
        let host = "https://br-test-api.ai.c-1.eu-central-1.aws.neon.tech";
        let api = format!("{host}/v1");
        for pasted in [
            host.to_string(),
            format!(" {host}/ "),
            api.clone(),
            format!("{api}/"),
        ] {
            assert_eq!(provider_base_url(&AIProviderType::Neon, &pasted), api);
        }
        // Every other provider keeps the address the user wrote.
        assert_eq!(
            provider_base_url(&AIProviderType::Custom, "https://one.test"),
            "https://one.test"
        );
        for refused in ["", "br-test.aws.neon.tech", "http://br-test.aws.neon.tech"] {
            assert!(validate_provider_endpoint(&AIProviderType::Neon, refused).is_err());
        }
    }

    /// `OllamaGpuMonitor.tsx` reads these names.
    #[test]
    fn a_running_ollama_model_reaches_the_monitor_under_its_field_names() {
        let model = OllamaRunningModel {
            name: "m".into(),
            size: 2,
            vram_size: 1,
            expires_at: "t".into(),
        };
        assert_eq!(
            serde_json::to_value(model).unwrap(),
            serde_json::json!({"name": "m", "size": 2, "vramSize": 1, "expiresAt": "t"})
        );
    }

    #[test]
    fn model_lists_are_read_in_every_shape_providers_use() {
        let ids = |provider, body| -> Vec<String> {
            model_entries(&provider, body)
                .iter()
                .filter_map(|m| m["id"].as_str().map(str::to_string))
                .collect()
        };
        let wrapped = serde_json::json!({"object": "list", "data": [{"id": "a"}]});
        assert_eq!(ids(AIProviderType::OpenAI, wrapped), ["a"]);
        assert_eq!(
            ids(AIProviderType::Together, serde_json::json!([{"id": "b"}])),
            ["b"]
        );
        let google = serde_json::json!({"models": [{"name": "models/c"}]});
        assert_eq!(ids(AIProviderType::Google, google), ["c"]);
        let ollama = serde_json::json!({"models": [{"name": "d:7b"}]});
        assert_eq!(ids(AIProviderType::Ollama, ollama), ["d:7b"]);
        assert!(ids(AIProviderType::OpenAI, serde_json::json!({})).is_empty());
        for odd in [
            serde_json::json!("ok"),
            serde_json::json!(1),
            serde_json::json!(true),
            serde_json::json!(null),
            serde_json::json!({"data": "ok"}),
        ] {
            assert!(ids(AIProviderType::OpenAI, odd.clone()).is_empty(), "{odd}");
            assert!(ids(AIProviderType::Google, odd.clone()).is_empty(), "{odd}");
        }
    }

    #[test]
    fn sampling_is_dropped_only_when_the_provider_refused_it() {
        let sent = serde_json::json!({"model": "m", "temperature": 0.3, "top_p": 0.9});
        let bad = reqwest::StatusCode::BAD_REQUEST;
        let refusal = "This model accepts 'temperature' only with the value 1.";
        let mut body = sent.clone();
        assert!(drop_refused_sampling(bad, refusal, &mut body));
        assert_eq!(body, serde_json::json!({"model": "m"}));
        // Nothing left to drop: the second refusal is the answer.
        assert!(!drop_refused_sampling(bad, refusal, &mut body));
        let mut body = sent.clone();
        assert!(!drop_refused_sampling(bad, "unknown model", &mut body));
        assert!(!drop_refused_sampling(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            refusal,
            &mut body
        ));
        assert_eq!(body, sent);
    }

    /// Answers each request with the next status and text, and returns the
    /// request bodies once `answers` is used up or the client stops asking.
    async fn chat_bodies_sent(answers: &[(u16, &str)]) -> (bool, Vec<serde_json::Value>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/chat", listener.local_addr().unwrap());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let sent = serde_json::json!({"model": "m", "temperature": 0.3, "top_p": 0.9});
        let call = post_openai_chat(&client, &url, Default::default(), sent);
        tokio::pin!(call);
        let mut bodies = Vec::new();
        for (status, text) in answers {
            let (socket, _) = tokio::select! {
                done = &mut call => return (done.unwrap().is_ok(), bodies),
                accepted = listener.accept() => accepted.unwrap(),
            };
            let serve = async {
                let mut reader = BufReader::new(socket);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    let line = line.trim().to_ascii_lowercase();
                    if let Some(value) = line.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if line.is_empty() {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await.unwrap();
                let answer = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                reader.get_mut().write_all(answer.as_bytes()).await.unwrap();
                serde_json::from_slice(&body).unwrap()
            };
            tokio::pin!(serve);
            tokio::select! {
                body = &mut serve => bodies.push(body),
                done = &mut call => {
                    bodies.push(serve.await);
                    return (done.unwrap().is_ok(), bodies);
                }
            }
        }
        (call.await.unwrap().is_ok(), bodies)
    }

    #[tokio::test]
    async fn a_refused_temperature_is_sent_again_once_and_no_other_error_is() {
        let refusal = "This model accepts 'temperature' only with the value 1.";
        let full = serde_json::json!({"model": "m", "temperature": 0.3, "top_p": 0.9});
        let bare = serde_json::json!({"model": "m"});

        let (ok, bodies) = chat_bodies_sent(&[(400, refusal), (200, "{}")]).await;
        assert!(ok);
        assert_eq!(bodies, [full.clone(), bare.clone()]);

        // Refused twice: the second refusal is the answer.
        let (ok, bodies) = chat_bodies_sent(&[(400, refusal), (400, refusal), (200, "{}")]).await;
        assert!(!ok);
        assert_eq!(bodies, [full.clone(), bare]);

        // The error names the field, in its own words or as the parameter.
        for named in [
            r#"{"error":{"message":"Unsupported value: 'temperature'","param":null}}"#,
            r#"{"error":{"message":"Unsupported value","param":"temperature"}}"#,
            r#"[{"error":{"message":"top_p is fixed for this model"}}]"#,
            r#"{"detail":[{"loc":["body","top_p"],"msg":"not allowed"}]}"#,
            r#"{"error":"temperature is not supported"}"#,
            r#"{"error":{"message":"temperature is not supported","param":""}}"#,
            // A router repeats the provider behind it, as text or as JSON in a string.
            r#"{"error":{"message":"Provider returned error","metadata":{"raw":"temperature is fixed"}}}"#,
            r#"{"error":{"message":"Provider returned error","metadata":{"raw":"{\"error\":{\"message\":\"bad\",\"param\":\"temperature\"}}"}}}"#,
        ] {
            let (ok, bodies) = chat_bodies_sent(&[(400, named), (200, "{}")]).await;
            assert!(ok, "{named}");
            assert_eq!(bodies.len(), 2, "{named}");
        }

        // Repeating the request, or naming another parameter, is not refusing it.
        let repeated = r#"{"error":{"message":"unknown model"},"request":{"temperature":0.3}}"#;
        let another = r#"{"error":{"message":"max_tokens is too high with this temperature","param":"max_tokens"}}"#;
        let behind = r#"{"error":{"message":"Provider returned error","metadata":{"raw":"{\"error\":{\"message\":\"too high with this temperature\",\"param\":\"max_tokens\"},\"request\":{\"temperature\":0.3}}"}}}"#;
        for other in [
            (400, "unknown model"),
            (400, repeated),
            (400, another),
            (400, behind),
            (429, refusal),
            (500, refusal),
        ] {
            let (ok, bodies) = chat_bodies_sent(&[other, (200, "{}")]).await;
            assert!(!ok);
            assert_eq!(bodies, std::slice::from_ref(&full), "{other:?}");
        }
    }

    #[test]
    fn bedrock_endpoint_validation_rejects_plaintext_and_url_credentials() {
        for url in [
            "http://bedrock-runtime.eu-north-1.amazonaws.com/openai/v1",
            "http://localhost/openai/v1",
            "https://user:secret@example.com/v1",
            "https://user@example.com/v1",
            "file:///tmp/bedrock",
            "invalid url",
        ] {
            assert!(validate_provider_endpoint(&AIProviderType::Bedrock, url).is_err());
        }
        assert!(validate_provider_endpoint(
            &AIProviderType::Bedrock,
            "https://bedrock-runtime.eu-north-1.amazonaws.com/openai/v1"
        )
        .is_ok());
        assert!(validate_provider_endpoint(&AIProviderType::Custom, "http://localhost/v1").is_ok());
    }

    #[tokio::test]
    async fn bedrock_public_entrypoints_reject_before_network_or_stream_registration() {
        let base = "http://plaintext.invalid/openai/v1".to_string();
        let request: AIRequest = serde_json::from_value(serde_json::json!({
            "provider_type": "bedrock", "model": "fixture-model",
            "base_url": base, "api_key": "fixture-key", "messages": []
        }))
        .unwrap();
        assert!(call_ai(request.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("HTTPS endpoint"));
        assert!(test_provider(
            AIProviderType::Bedrock,
            base.clone(),
            Some("fixture-key".into()),
            Some("fixture-model".into())
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("HTTPS endpoint"));
        assert!(
            list_models(AIProviderType::Bedrock, base, Some("fixture-key".into()))
                .await
                .unwrap_err()
                .to_string()
                .contains("HTTPS endpoint")
        );
        let sink = crate::ai_core::cli_impl::StdioEventSink;
        assert!(crate::ai_stream::ai_chat_stream_with_sink(
            &sink,
            request.clone(),
            "bedrock-unsafe"
        )
        .await
        .unwrap_err()
        .contains("HTTPS endpoint"));
        let client = reqwest::Client::new();
        assert!(crate::ai_native::call(&client, &request)
            .await
            .unwrap_err()
            .to_string()
            .contains("HTTPS endpoint"));
        assert!(crate::ai_native::stream(
            &client,
            &request,
            &sink,
            "bedrock-unsafe-native",
            &std::sync::atomic::AtomicBool::new(false)
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("HTTPS endpoint"));
    }

    #[tokio::test]
    async fn bedrock_runtime_requires_a_model_and_never_lists_models() {
        let base = "https://bedrock-runtime.eu-north-1.amazonaws.com/openai/v1".to_string();
        let missing = test_provider(
            AIProviderType::Bedrock,
            base.clone(),
            Some("fixture-key".into()),
            None,
        )
        .await
        .unwrap_err();
        assert!(missing.to_string().contains("model ID"));

        let catalog = list_models(AIProviderType::Bedrock, base, None)
            .await
            .unwrap_err();
        assert!(catalog.to_string().contains("does not provide GET /models"));
    }

    #[tokio::test]
    async fn bedrock_test_sends_a_bounded_chat_completion_to_the_selected_model() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            let length = loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert!(!line.is_empty());
                if line == "\r\n" {
                    break headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|n| n.parse::<usize>().ok())
                        })
                        .unwrap();
                }
                headers.push_str(&line);
            };
            assert!(headers.starts_with("POST /openai/v1/chat/completions HTTP/1.1"));
            assert!(headers
                .to_ascii_lowercase()
                .contains("authorization: bearer fixture-key"));
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["model"], "openai.gpt-oss-120b-1:0");
            assert_eq!(body["max_tokens"], 1);
            let mut socket = reader.into_inner();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
        });

        let ok = test_provider(
            AIProviderType::Bedrock,
            format!("http://{addr}/openai/v1/"),
            Some("fixture-key".into()),
            Some("openai.gpt-oss-120b-1:0".into()),
        )
        .await
        .unwrap();
        assert!(ok);
        peer.await.unwrap();
    }
}

#[cfg(test)]
mod bounded_reply_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    const OVER_LIMIT: &str = "exceeded the maximum allowed size";

    async fn read_request_head(socket: &mut TcpStream) {
        let mut raw = Vec::new();
        let mut part = [0u8; 4096];
        let header_end = loop {
            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            let read = socket.read(&mut part).await.unwrap_or(0);
            assert!(read > 0, "client closed before sending request headers");
            raw.extend_from_slice(&part[..read]);
        };
        let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while raw.len() < header_end + length {
            let read = socket.read(&mut part).await.unwrap_or(0);
            assert!(read > 0, "client closed before sending its request body");
            raw.extend_from_slice(&part[..read]);
        }
    }

    /// Answers the next connection with `head` and `body`, then either closes
    /// or holds the socket open until the client closes it.
    async fn one_response(
        head: String,
        body: Vec<u8>,
        wait_for_client_close: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request_head(&mut socket).await;
            let _ = socket.write_all(head.as_bytes()).await;
            if !body.is_empty() {
                let _ = socket.write_all(&body).await;
            }
            if wait_for_client_close {
                let close = async {
                    let mut buf = [0u8; 256];
                    while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {}
                };
                tokio::time::timeout(Duration::from_secs(3), close)
                    .await
                    .expect("peer closed the connection before the fixture close deadline");
            } else {
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{address}"), server)
    }

    /// Outer join deadline (10s) is longer than the fixture close deadline (3s)
    /// so a peer that never closes fails as a fixture timeout, not a join hang.
    async fn join_server(server: tokio::task::JoinHandle<()>) {
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("fixture server finished before the outer join deadline")
            .unwrap();
    }

    #[test]
    fn ollama_pull_line_cap_measures_each_line_without_its_delimiter() {
        let limit = 32;

        // Exact-limit line with LF, CRLF, or an unterminated tail.
        for suffix in ["\n", "\r\n", ""] {
            let mut decoder = PullLineDecoder::default();
            let input = format!("{}{}", "x".repeat(limit), suffix);
            let lines = decoder.push(input.as_bytes(), limit).unwrap();
            if suffix.is_empty() {
                assert!(lines.is_empty());
                assert_eq!(decoder.finish().unwrap().len(), limit);
            } else {
                assert_eq!(lines, ["x".repeat(limit)]);
                assert_eq!(decoder.finish().unwrap(), "");
            }
        }

        // Oversized complete line (with another line behind it) and oversized tail.
        for body in [
            format!("{}\nshort\n", "x".repeat(limit + 1)),
            "x".repeat(limit + 1),
        ] {
            let mut decoder = PullLineDecoder::default();
            let error = decoder.push(body.as_bytes(), limit).unwrap_err();
            assert!(
                error.contains("exceeded the maximum allowed size"),
                "{error}"
            );
        }

        // Multiple short lines plus an exact-limit line in one chunk exceed the
        // cap in total length, but each line on its own fits.
        let first = "a".repeat(10);
        let second = "b".repeat(11);
        let exact = "c".repeat(limit);
        let mut decoder = PullLineDecoder::default();
        let chunk = format!("{first}\n{second}\r\n{exact}\nleftover");
        let lines = decoder.push(chunk.as_bytes(), limit).unwrap();
        assert_eq!(lines, [first, second, exact]);
        assert_eq!(decoder.finish().unwrap(), "leftover");
    }

    #[test]
    fn ollama_pull_decoder_rejects_invalid_utf8_and_keeps_only_incomplete_suffix() {
        let limit = 1024;
        // Bypass report: initial 0xFF followed by a flood of valid bytes.
        let mut decoder = PullLineDecoder::default();
        let mut first = vec![0xFF];
        first.extend_from_slice(&[b'a'; 16 * 1024]);
        let error = decoder.push(&first, limit).unwrap_err();
        assert!(error.contains("invalid UTF-8"), "{error}");
        assert!(decoder.pending.is_empty(), "pending cleared on error");

        // Incomplete sequence followed by an invalid continuation byte.
        let mut decoder = PullLineDecoder::default();
        assert!(decoder.push(b"abc\xE2", limit).unwrap().is_empty());
        assert_eq!(decoder.pending, [0xE2]);
        assert!(decoder
            .push(b"\xFFmore", limit)
            .unwrap_err()
            .contains("invalid UTF-8"));

        // Overlong encoding inside a JSON line is permanently invalid.
        let mut decoder = PullLineDecoder::default();
        assert!(decoder.push(b"{\"status\":\"\xC0\xAF\"}\n", limit).is_err());

        // A 2-byte char and a 4-byte char fed one byte per chunk decode whole.
        let source = "{\"status\":\"pé🦀\"}\n";
        let mut decoder = PullLineDecoder::default();
        let mut lines = Vec::new();
        for byte in source.as_bytes() {
            lines.extend(decoder.push(&[*byte], limit).unwrap());
        }
        assert_eq!(lines.len(), 1);
        assert_eq!(decoder.pending.len(), 0);
        let parsed: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(parsed["status"], "pé🦀");

        // Retained incomplete-character bytes count toward the open line limit.
        let mut decoder = PullLineDecoder::default();
        assert!(decoder.push(b"01234567", 10).unwrap().is_empty());
        assert!(decoder.push(&[0xF0, 0x9F], 10).unwrap().is_empty()); // 8 + 2 = exact limit
        assert_eq!(decoder.pending.len(), 2);
        let error = decoder.push(&[0xA6], 10).unwrap_err(); // 8 + 3 = over limit
        assert!(
            error.contains("exceeded the maximum allowed size"),
            "{error}"
        );
        assert!(
            decoder.pending.is_empty(),
            "pending cleared on line-limit error"
        );

        // A CR inside an open line is only a delimiter once LF or EOF follows it.
        let mut decoder = PullLineDecoder::default();
        assert!(decoder.push(b"ab\r", 3).unwrap().is_empty());
        let error = decoder.push(&[0xC3], 3).unwrap_err(); // 3 + 1 bytes, CR not stripped
        assert!(
            error.contains("exceeded the maximum allowed size"),
            "{error}"
        );
        assert!(decoder.pending.is_empty() && decoder.buffer.is_empty());

        // Truncated UTF-8 at EOF is refused by finish(); completing it is accepted.
        let mut decoder = PullLineDecoder::default();
        assert!(decoder.push(b"{\"status\":\"", 64).unwrap().is_empty());
        assert!(decoder.push(&[0xE2, 0x82], 64).unwrap().is_empty());
        assert!(decoder.finish().is_err(), "truncated UTF-8 refused at EOF");
        assert!(decoder.push(&[0xAC], 64).unwrap().is_empty());
        assert_eq!(decoder.finish().unwrap(), "{\"status\":\"€");
    }

    fn content_length_head(status: &str, length: usize, content_type: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
        )
    }

    fn chunked_frame(data: &[u8]) -> Vec<u8> {
        let mut frame = format!("{:x}\r\n", data.len()).into_bytes();
        frame.extend_from_slice(data);
        frame.extend_from_slice(b"\r\n");
        frame
    }

    #[tokio::test]
    async fn a_body_under_or_at_the_limit_is_read_whole_with_and_without_content_length() {
        let json_body = br#"{"data":[{"id":"model-a"}]}"#;
        let head = content_length_head("200 OK", json_body.len(), "application/json");
        let (base, server) = one_response(head, json_body.to_vec(), false).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client.get(&base).send().await.unwrap();
        let parsed: serde_json::Value = read_response_json_bounded(response, json_body.len())
            .await
            .unwrap();
        join_server(server).await;
        let expected: serde_json::Value = serde_json::from_slice(json_body).unwrap();
        assert_eq!(parsed, expected);

        let full = "half one, half two";
        let mut framed = chunked_frame(&full.as_bytes()[..9]);
        framed.extend_from_slice(&chunked_frame(&full.as_bytes()[9..]));
        framed.extend_from_slice(b"0\r\n\r\n");
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            .to_string();
        for limit in [full.len(), full.len() + 100] {
            let (base, server) = one_response(head.clone(), framed.clone(), false).await;
            let response = client.get(&base).send().await.unwrap();
            let text = read_response_text_bounded(response, limit).await.unwrap();
            join_server(server).await;
            assert_eq!(text, full);
        }
    }

    #[tokio::test]
    async fn content_length_over_the_limit_is_refused_before_any_body_byte_arrives() {
        let limit = 4096;
        let head = content_length_head("200 OK", limit + 1, "application/json");
        // The server never writes a body byte and waits for the client to close.
        let (base, server) = one_response(head, Vec::new(), true).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client.get(&base).send().await.unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            read_response_text_bounded(response, limit),
        )
        .await
        .expect("refusal must not wait for body bytes")
        .expect_err("over-limit Content-Length must be refused");
        assert!(error.to_string().contains(OVER_LIMIT), "{error}");
        assert!(error.to_string().contains("4096"), "{error}");
        join_server(server).await;
    }

    #[tokio::test]
    async fn chunked_body_over_the_limit_is_refused_as_it_arrives_without_waiting_for_eof() {
        let limit = 4096;
        let mut framed = chunked_frame(&vec![b'a'; 2048]);
        framed.extend_from_slice(&chunked_frame(&vec![b'b'; 2048]));
        framed.extend_from_slice(&chunked_frame(&vec![b'c'; 2048]));
        // No terminating zero chunk and the connection stays open.
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
            .to_string();
        let (base, server) = one_response(head, framed, true).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client.get(&base).send().await.unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            read_response_bytes_bounded(response, limit),
        )
        .await
        .expect("refusal must not wait for end of stream")
        .expect_err("body past the limit must be refused");
        assert!(error.to_string().contains(OVER_LIMIT), "{error}");
        join_server(server).await;
    }

    #[test]
    fn stream_reply_budget_stops_past_the_limit_and_keeps_refusing() {
        let mut budget = StreamReplyBudget::new(1024);
        budget.add(600).unwrap();
        budget.add(424).unwrap();
        let error = budget.add(1).unwrap_err().to_string();
        assert!(
            error.contains(OVER_LIMIT) && error.contains("1024"),
            "{error}"
        );
        assert!(budget.add(0).is_err());
        let mut overflow = StreamReplyBudget::new(8);
        assert!(overflow.add(usize::MAX).is_err());
        assert!(overflow.add(usize::MAX).is_err());
    }

    fn custom_request(base_url: String) -> AIRequest {
        serde_json::from_value(serde_json::json!({
            "provider_type": "custom", "model": "m", "base_url": base_url,
            "api_key": "fixture-key",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn whole_chat_model_list_and_error_bodies_enforce_the_production_caps() {
        // Non-streaming OpenAI-compatible chat completion JSON body.
        let (base, server) = one_response(
            content_length_head("200 OK", MAX_JSON_BODY_BYTES + 1, "application/json"),
            Vec::new(),
            true,
        )
        .await;
        let error = tokio::time::timeout(Duration::from_secs(5), call_ai(custom_request(base)))
            .await
            .expect("whole chat reply must be refused from its header")
            .unwrap_err()
            .to_string();
        assert!(error.contains(OVER_LIMIT), "{error}");
        join_server(server).await;

        // Model catalog JSON body through list_models.
        let (base, server) = one_response(
            content_length_head("200 OK", MAX_JSON_BODY_BYTES + 1, "application/json"),
            Vec::new(),
            true,
        )
        .await;
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            list_models(AIProviderType::OpenAI, base, Some("fixture-key".into())),
        )
        .await
        .expect("model catalog must be refused from its header")
        .unwrap_err()
        .to_string();
        assert!(error.contains(OVER_LIMIT), "{error}");
        join_server(server).await;

        // Non-success error body of post_openai_chat: keeps status and the size reason.
        let (base, server) = one_response(
            content_length_head(
                "500 Internal Server Error",
                MAX_ERROR_BODY_BYTES + 1,
                "text/html",
            ),
            Vec::new(),
            true,
        )
        .await;
        let error = tokio::time::timeout(Duration::from_secs(5), call_ai(custom_request(base)))
            .await
            .expect("error body must be refused from its header")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("500") && error.contains(OVER_LIMIT),
            "{error}"
        );
        join_server(server).await;

        // A normal whole chat reply well under the cap still succeeds end to end.
        let reply = serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "fine"}, "finish_reason": "stop"}]
        })
        .to_string();
        let (base, server) = one_response(
            content_length_head("200 OK", reply.len(), "application/json"),
            reply.into_bytes(),
            false,
        )
        .await;
        let answer = call_ai(custom_request(base)).await.unwrap();
        join_server(server).await;
        assert_eq!(answer.content, "fine");
    }

    fn adapter_request(
        provider: &str,
        model: &str,
        base_url: String,
        extra: serde_json::Value,
    ) -> AIRequest {
        let mut value = serde_json::json!({
            "provider_type": provider, "model": model, "base_url": base_url,
            "api_key": "fixture-key",
            "messages": [{"role": "user", "content": "hi"}]
        });
        if let (Some(obj), Some(extra_obj)) = (value.as_object_mut(), extra.as_object()) {
            for (key, val) in extra_obj {
                obj.insert(key.clone(), val.clone());
            }
        }
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn native_and_responses_adapters_keep_503_status_on_oversized_error_body() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for provider in ["native", "responses"] {
            let (base, server) = one_response(
                content_length_head(
                    "503 Service Unavailable",
                    MAX_ERROR_BODY_BYTES + 1,
                    "application/json",
                ),
                Vec::new(),
                true,
            )
            .await;
            let error = match provider {
                "native" => {
                    let request =
                        adapter_request("openrouter", "fixture-model", base, serde_json::json!({}));
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        crate::ai_native::call(&client, &request),
                    )
                    .await
                    .expect("native call refused headers promptly")
                    .unwrap_err()
                    .to_string()
                }
                _ => {
                    let request = adapter_request(
                        "openai",
                        "gpt-4o",
                        base,
                        serde_json::json!({"use_responses_api": true}),
                    );
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        crate::openai_responses::call(&client, &request),
                    )
                    .await
                    .expect("responses call refused headers promptly")
                    .unwrap_err()
                    .to_string()
                }
            };
            assert!(error.contains("503"), "{provider}: {error}");
            assert!(error.contains(OVER_LIMIT), "{provider}: {error}");
            join_server(server).await;
        }
    }

    #[tokio::test]
    async fn gemini_and_anthropic_use_error_cap_only_for_unsuccessful_status() {
        let pad = "a".repeat(MAX_ERROR_BODY_BYTES);
        let gemini_ok = serde_json::json!({
            "candidates": [{"content": {"parts": [{"text": &pad}]}, "finishReason": "STOP"}]
        })
        .to_string();
        let anthropic_ok = serde_json::json!({
            "content": [{"type": "text", "text": &pad}], "stop_reason": "end_turn"
        })
        .to_string();
        for (provider, model, success_body) in [
            ("google", "gemini-2.0-flash", gemini_ok),
            ("anthropic", "claude-3-5-sonnet-latest", anthropic_ok),
        ] {
            let declared = success_body.len();
            assert!(declared > MAX_ERROR_BODY_BYTES && declared < MAX_JSON_BODY_BYTES);
            let request_for =
                |base: String| adapter_request(provider, model, base, serde_json::json!({}));

            // An error body of the exact same declared size is refused from headers.
            let (base, server) = one_response(
                content_length_head("500 Internal Server Error", declared, "application/json"),
                Vec::new(),
                true,
            )
            .await;
            let error = tokio::time::timeout(Duration::from_secs(5), call_ai(request_for(base)))
                .await
                .expect("oversized error body refused from headers")
                .unwrap_err()
                .to_string();
            assert!(error.contains(OVER_LIMIT), "{provider}: {error}");
            join_server(server).await;

            // An equally sized successful JSON reply is accepted.
            let (base, server) = one_response(
                content_length_head("200 OK", declared, "application/json"),
                success_body.into_bytes(),
                false,
            )
            .await;
            let answer = tokio::time::timeout(Duration::from_secs(10), call_ai(request_for(base)))
                .await
                .expect("successful large reply read promptly")
                .unwrap();
            join_server(server).await;
            assert_eq!(answer.content, pad);
        }
    }

    async fn bounded_vs_reqwest_text(content_type: Option<&str>, body: &[u8]) -> (String, String) {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let head = |length: usize| {
            let content_type = match content_type {
                Some(value) => format!("Content-Type: {value}\r\n"),
                None => String::new(),
            };
            format!(
                "HTTP/1.1 200 OK\r\n{content_type}Content-Length: {length}\r\nConnection: close\r\n\r\n"
            )
        };
        let (base, server) = one_response(head(body.len()), body.to_vec(), false).await;
        let response = client.get(&base).send().await.unwrap();
        let bounded = read_response_text_bounded(response, body.len())
            .await
            .unwrap();
        join_server(server).await;

        let (base, server) = one_response(head(body.len()), body.to_vec(), false).await;
        let reference = client
            .get(&base)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        join_server(server).await;
        (bounded, reference)
    }

    #[tokio::test]
    async fn utf8_bom_is_stripped_and_matches_reqwest_text() {
        let clean = "Hello, monde! Euro sign: € and accents: éà";
        let mut with_bom = b"\xEF\xBB\xBF".to_vec();
        with_bom.extend_from_slice(clean.as_bytes());

        for content_type in [Some("text/plain; charset=utf-8"), Some("text/plain"), None] {
            let (bounded, reference) = bounded_vs_reqwest_text(content_type, &with_bom).await;
            assert_eq!(bounded, clean, "{content_type:?}");
            assert_eq!(reference, clean, "{content_type:?}");
            assert!(!bounded.starts_with('\u{FEFF}'));

            let (plain, plain_ref) = bounded_vs_reqwest_text(content_type, clean.as_bytes()).await;
            assert_eq!(plain, plain_ref);
            assert_eq!(plain, clean);
        }
    }

    #[tokio::test]
    async fn windows_1252_and_iso_8859_1_match_reqwest_text_and_keep_the_byte_cap() {
        // Includes smart quotes, euro sign, en-dash and Latin-1 letters/currency.
        let raw = [0x22u8, 0x93, 0x94, 0x80, 0x96, 0xE9, 0xA3, 0xB0];
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        for content_type in [
            "text/plain; charset=windows-1252",
            "text/plain; charset=iso-8859-1",
            "text/plain; charset=\"windows-1252\"",
            "text/plain; CHARSET=WINDOWS-1252",
        ] {
            let (bounded, reference) = bounded_vs_reqwest_text(Some(content_type), &raw).await;
            assert_eq!(bounded, reference, "{content_type}");
            assert_eq!(
                bounded,
                "\u{0022}\u{201C}\u{201D}\u{20AC}\u{2013}\u{00E9}\u{00A3}\u{00B0}"
            );

            // One byte less than the raw length still trips the byte cap.
            let (base, server) = one_response(
                content_length_head("200 OK", raw.len(), content_type),
                raw.to_vec(),
                false,
            )
            .await;
            let response = client.get(&base).send().await.unwrap();
            let error = read_response_text_bounded(response, raw.len() - 1)
                .await
                .unwrap_err();
            join_server(server).await;
            assert!(error.to_string().contains(OVER_LIMIT), "{error}");
        }
    }

    #[tokio::test]
    async fn quoted_charset_trap_and_bom_overrides_match_reqwest_text() {
        // A naive split on ';' would mistake the quoted note for a charset param.
        let trap = r#"text/plain; note="x;charset=windows-1252;y"; charset=utf-8"#;
        let (bounded, reference) = bounded_vs_reqwest_text(Some(trap), b"\xC3\xA9").await;
        assert_eq!(bounded, reference);
        assert_eq!(bounded, "\u{00E9}");

        // UTF-16LE BOM selects UTF-16LE even with a charset=utf-8 header.
        for content_type in [Some("text/plain; charset=utf-8"), None] {
            let (bounded, reference) =
                bounded_vs_reqwest_text(content_type, b"\xFF\xFE\x41\x00").await;
            assert_eq!(bounded, reference);
            assert_eq!(bounded, "A");
        }

        // UTF-8 BOM overrides a discordant windows-1252 charset declaration.
        let discordant = b"\xEF\xBB\xBF\xC3\xA9";
        let (bounded, reference) =
            bounded_vs_reqwest_text(Some("text/plain; charset=windows-1252"), discordant).await;
        assert_eq!(bounded, reference);
        assert_eq!(bounded, "\u{00E9}");
    }
}
