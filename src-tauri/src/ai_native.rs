// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Foreground provider contracts and opaque turn replay. No durable storage.

use crate::ai::{AIError, AIProviderType, AIRequest, AIResponse, AIToolCall};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Serialize, Deserialize)]
pub struct NativeTurn {
    provider: AIProviderType,
    model: String,
    endpoint: String,
    scope: String,
    transport: String,
    payload: Value,
}

// Never print opaque thinking/signatures through AIRequest/AIResponse Debug.
impl std::fmt::Debug for NativeTurn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NativeTurn(<opaque>)")
    }
}

fn invalid(message: &str) -> AIError {
    AIError::InvalidResponse(message.to_owned())
}

/// The arguments of a native tool call. A tool without parameters may come
/// back with `""` (or only whitespace) instead of `"{}"`: that is the empty
/// object. Anything else has to parse; whether it is an object is checked by
/// the caller.
pub(crate) fn tool_arguments(raw: &str) -> Option<Value> {
    if raw.trim().is_empty() {
        return Some(json!({}));
    }
    serde_json::from_str(raw).ok()
}

/// The text that `sent` adds to the arguments a call has `so_far`. Some servers
/// write them as an object: it is all of them, so it is never joined to another
/// piece. Any other type is an error, because a call that lost its arguments
/// would act on the defaults of the tool.
pub(crate) fn arguments_text(tool: &str, so_far: &str, sent: &Value) -> Result<String, String> {
    match sent {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text.clone()),
        // Says nothing: a call can open with it and its text come after.
        Value::Object(fields) if fields.is_empty() => Ok(String::new()),
        // The empty object, as PHP writes it.
        Value::Array(items) if items.is_empty() => Ok(String::new()),
        Value::Object(_) if so_far.is_empty() => Ok(sent.to_string()),
        _ => Err(format!(
            "The arguments of the call to {} cannot be read, so it was not run.",
            if tool.is_empty() { "a tool" } else { tool }
        )),
    }
}

/// Whether `sent` says again all the arguments a call has `so_far`, as text or
/// as an object: some servers may end a stream with the whole call.
pub(crate) fn repeats_arguments(so_far: &str, sent: &Value) -> bool {
    let object = |text: &str| serde_json::from_str(text).ok().filter(Value::is_object);
    let said = match sent {
        Value::String(text) => object(text),
        sent => Some(sent.clone()).filter(Value::is_object),
    };
    said.is_some() && said == object(so_far)
}

/// The arguments a tool can run with. Arguments that were cut are an error: a
/// call that ran without them would act on its defaults.
pub(crate) fn whole_arguments(tool: &str, raw: &str) -> Result<Value, String> {
    // Some servers encode the object twice, and write `null` when there is none;
    // the empty object of PHP is `[]`.
    let parsed = match tool_arguments(raw) {
        Some(Value::String(inner)) => tool_arguments(&inner),
        parsed => parsed,
    };
    match parsed.filter(|_| !tool.is_empty()) {
        Some(none) if none.is_null() || none == json!([]) => Ok(json!({})),
        Some(arguments) if arguments.is_object() => Ok(arguments),
        _ => Err(not_whole(tool)),
    }
}

fn not_whole(tool: &str) -> String {
    format!(
        "The call to {} did not arrive whole, so it was not run. If the reply reached its token limit, raise Max Response Length in the AI settings, or ask for smaller steps.",
        if tool.is_empty() { "a tool" } else { tool }
    )
}

/// Whether a reply ended at a limit of tokens, in the words of any provider.
pub(crate) fn cut_short(reason: Option<&str>) -> bool {
    let limits = [
        "length",
        "max_tokens",
        "model_length",
        "model_context_window_exceeded",
    ];
    reason.is_some_and(|reason| {
        limits
            .iter()
            .any(|limit| limit.eq_ignore_ascii_case(reason))
    })
}

/// The calls of a reply that was `cut` at the limit. One without arguments is an
/// error: the cut can have come just after its name, and it would run with the
/// defaults of its tool.
pub(crate) fn uncut_calls(
    cut: bool,
    calls: Option<Vec<AIToolCall>>,
) -> Result<Option<Vec<AIToolCall>>, String> {
    let mut said = calls.iter().flatten().filter(|_| cut);
    match said.find(|call| call.arguments == json!({})) {
        Some(call) => Err(not_whole(&call.name)),
        None => Ok(calls),
    }
}

fn tool_name(block: &Value) -> String {
    block["name"].as_str().unwrap_or("a tool").to_owned()
}

fn complete_reason(reason: Option<&str>) -> bool {
    matches!(
        reason,
        Some("stop" | "tool_calls" | "end_turn" | "tool_use" | "stop_sequence")
    )
}

pub(crate) fn transport(request: &AIRequest) -> &'static str {
    match request.provider_type {
        AIProviderType::OpenAI if request.use_responses_api.unwrap_or(false) => "responses",
        AIProviderType::Anthropic => "anthropic",
        _ => "chat",
    }
}

pub(crate) fn capture(request: &AIRequest, payload: Value) -> Option<NativeTurn> {
    request
        .turn_scope
        .as_ref()
        .filter(|s| !s.is_empty())
        .map(|scope| NativeTurn {
            provider: request.provider_type.clone(),
            model: request.model.clone(),
            endpoint: request.base_url.trim_end_matches('/').to_owned(),
            scope: scope.clone(),
            transport: transport(request).to_owned(),
            payload,
        })
}

pub(crate) fn replay<'a>(request: &AIRequest, turn: &'a NativeTurn) -> Result<&'a Value, AIError> {
    if turn.provider != request.provider_type
        || turn.model != request.model
        || turn.endpoint != request.base_url.trim_end_matches('/')
        || Some(&turn.scope) != request.turn_scope.as_ref()
        || turn.scope.is_empty()
        || turn.transport != transport(request)
    {
        return Err(invalid(
            "Native turn belongs to a different model, endpoint or foreground turn",
        ));
    }
    Ok(&turn.payload)
}

/// The most the native turns of a history can weigh together.
const HISTORY_LIMIT: usize = 16 * 1024 * 1024;

/// An error when `turn` could not go back with the turns before it: its `calls`
/// must not run, because their results could not be sent. Without calls it is
/// the end of its turn, and stays here.
pub(crate) fn fits_history(
    request: &AIRequest,
    turn: Option<&NativeTurn>,
    calls: Option<&Vec<AIToolCall>>,
) -> Result<(), AIError> {
    let Some(turn) = turn.filter(|_| calls.is_some_and(|calls| !calls.is_empty())) else {
        return Ok(());
    };
    let before = request
        .messages
        .iter()
        .filter_map(|m| m.native_turn.as_ref());
    let weight = |turn: &NativeTurn| turn.payload.to_string().len();
    if before.map(weight).sum::<usize>() + weight(turn) > HISTORY_LIMIT {
        return Err(too_heavy());
    }
    Ok(())
}

fn too_heavy() -> AIError {
    invalid(
        "The answers of this turn are over 16 MiB together and could not be sent back, so the last calls were not run",
    )
}

pub(crate) fn validate_history(request: &AIRequest) -> Result<(), AIError> {
    let mut size = 0;
    let mut pending = std::collections::BTreeSet::new();
    let mut native_seen = false;
    for message in &request.messages {
        if message.role == "tool" && native_seen {
            let id = message
                .tool_call_id
                .as_ref()
                .ok_or_else(|| invalid("Missing native tool result ID"))?;
            if !pending.remove(id) {
                return Err(invalid("Unexpected or duplicate native tool result"));
            }
        } else if !pending.is_empty() {
            return Err(invalid(
                "Native tool results must immediately follow their assistant turn",
            ));
        }
        if let Some(turn) = &message.native_turn {
            if message.role != "assistant" {
                return Err(invalid("Native state is only valid on assistant messages"));
            }
            native_seen = true;
            let payload = replay(request, turn)?;
            let calls: Vec<&Value> = match transport(request) {
                "responses" => payload
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|v| v["type"] == "function_call")
                    .collect(),
                "anthropic" => payload
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|v| v["type"] == "tool_use")
                    .collect(),
                _ => payload["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .collect(),
            };
            for call in calls {
                let field = if transport(request) == "responses" {
                    "call_id"
                } else {
                    "id"
                };
                let id = call[field]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| invalid("Missing native tool ID"))?;
                if !pending.insert(id.to_owned()) {
                    return Err(invalid("Duplicate native tool call ID"));
                }
            }
            size += payload.to_string().len();
            if size > HISTORY_LIMIT {
                return Err(invalid("Native foreground history exceeds 16 MiB"));
            }
        } else if native_seen {
            // An answer that came without its turn still has its calls answered.
            let calls = message.tool_calls_echo.iter().flatten();
            pending.extend(calls.map(|call| call.id.clone()));
        }
    }
    if native_seen {
        for result in request.tool_results.iter().flatten() {
            if !pending.remove(&result.tool_call_id) {
                return Err(invalid("Unexpected or duplicate native tool result"));
            }
        }
    }
    if !pending.is_empty() {
        return Err(invalid("Missing native tool results"));
    }
    Ok(())
}

/// The Anthropic models that run on the native contract: adaptive thinking
/// steered by `output_config.effort`, and no sampling parameters. Their API
/// returns 400 on `temperature` / `top_p` / `top_k` and on `thinking:
/// {type: "enabled", budget_tokens}`, which is exactly what the legacy
/// adapter sends, so on the legacy path every call to them failed. Opus 4.6,
/// Sonnet 4.6 and the older models still accept both and stay legacy. The
/// webview keeps the same list (`ANTHROPIC_NATIVE_MODELS` in
/// `aiChatNativeTurn.ts`); a test holds the two equal.
pub(crate) const ANTHROPIC_NATIVE_MODELS: &[&str] = &[
    "claude-fable-5-2",
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-fable-5-1",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-opus-5",
    "claude-sonnet-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
];

pub(crate) fn modern_anthropic(request: &AIRequest) -> bool {
    request.provider_type == AIProviderType::Anthropic
        && ANTHROPIC_NATIVE_MODELS.contains(&request.model.as_str())
}

fn model_studio(request: &AIRequest) -> bool {
    if !matches!(
        request.provider_type,
        AIProviderType::Qwen | AIProviderType::Custom
    ) || !matches!(
        request.model.as_str(),
        "qwen3.8-flash"
            | "qwen3.8-max-0902"
            | "qwen3.8-2.4t-a95b"
            | "deepseek-v4-pro-0813"
            | "deepseek-v4.1-flash"
            | "kimi-k3"
    ) {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(&request.base_url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    let workspace = host
        .strip_suffix(".ap-southeast-1.maas.aliyuncs.com")
        .is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        });
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path().trim_end_matches('/') == "/compatible-mode/v1"
        && (host == "dashscope-intl.aliyuncs.com" || workspace)
}

pub(crate) fn modern_chat(request: &AIRequest) -> bool {
    (model_studio(request)
        || matches!(
            (&request.provider_type, request.model.as_str()),
            (AIProviderType::Kimi, "kimi-k3")
                | (AIProviderType::Nvidia | AIProviderType::OpenRouter, _)
                | (AIProviderType::Xai, "grok-4.7")
                | (
                    AIProviderType::OpenAI,
                    "gpt-6-astra" | "gpt-6-sol" | "gpt-6-luna"
                )
        ))
        && !request.use_responses_api.unwrap_or(false)
}

/// Reasoning efforts of a reviewed provider/model contract; empty when the
/// model has none (or has not been reviewed).
pub(crate) fn reasoning_efforts(request: &AIRequest) -> &'static [&'static str] {
    let studio = model_studio(request);
    match (&request.provider_type, request.model.as_str()) {
        (_, "qwen3.8-flash" | "qwen3.8-max-0902") if studio => &["none", "low", "medium", "xhigh"],
        (_, "qwen3.8-2.4t-a95b") if studio => &["low", "medium", "xhigh"],
        (_, "kimi-k3" | "deepseek-v4-pro-0813" | "deepseek-v4.1-flash") if studio => {
            &["low", "high", "max"]
        }
        (AIProviderType::OpenAI, "gpt-6-astra") => &["low", "medium", "high", "xhigh", "max"],
        (
            AIProviderType::OpenAI,
            "gpt-6-sol" | "gpt-6-luna" | "gpt-5.6" | "gpt-5.6-sol" | "gpt-5.6-terra"
            | "gpt-5.6-luna",
        ) => &["none", "low", "medium", "high", "xhigh", "max"],
        (AIProviderType::Kimi, "kimi-k3")
        | (AIProviderType::Nvidia, "moonshotai/kimi-k3" | "z-ai/glm-5.3" | "z-ai/glm-5.3-flash") => {
            &["low", "high", "max"]
        }
        (AIProviderType::Xai, "grok-4.7") => &["low", "medium", "high", "xhigh"],
        (AIProviderType::Anthropic, model) if ANTHROPIC_NATIVE_MODELS.contains(&model) => {
            &["low", "medium", "high", "xhigh", "max"]
        }
        _ => &[],
    }
}

/// Budget sliders are translated only for reviewed provider/model contracts.
/// Explicit effort is validated, never silently downgraded.
pub(crate) fn effort(request: &AIRequest) -> Result<Option<String>, AIError> {
    let model = request.model.as_str();
    let studio = model_studio(request);
    let allowed = reasoning_efforts(request);
    if let Some(explicit) = &request.reasoning_effort {
        if !allowed.contains(&explicit.as_str()) {
            return Err(invalid(
                "Unsupported reasoning effort for this provider/model",
            ));
        }
        return Ok(Some(explicit.clone()));
    }
    let Some(budget) = request.thinking_budget else {
        return Ok(None);
    };
    if allowed.is_empty() {
        return Ok(None);
    }
    let mapped = if studio && model.starts_with("qwen3.8-") {
        match budget {
            0 if allowed.contains(&"none") => "none",
            0..=4096 => "low",
            4097..=16384 => "medium",
            _ => "xhigh",
        }
    } else {
        match budget {
            0 if allowed.contains(&"none") => "none",
            0..=5_000 => "low",
            5_001..=20_000 if allowed.contains(&"medium") => "medium",
            5_001..=50_000 => "high",
            50_001..=99_999 if allowed.contains(&"xhigh") => "xhigh",
            _ if allowed.contains(&"max") => "max",
            _ => "xhigh",
        }
    };
    Ok(Some(mapped.to_owned()))
}

/// The conversation in the Chat Completions dialect. A tool result carries the
/// id of the call it answers, and the assistant turn that made the call lists
/// it: without the pair, providers refuse the request or call the tool again.
pub(crate) fn chat_messages(request: &AIRequest) -> Result<Vec<Value>, AIError> {
    let mut messages = Vec::new();
    for message in &request.messages {
        if let Some(turn) = &message.native_turn {
            let native = replay(request, turn)?;
            if native["role"] != "assistant" {
                return Err(invalid("Invalid native assistant message"));
            }
            messages.push(native.clone());
        } else {
            let mut value = json!({"role":message.role,"content":message.to_openai_content()});
            if let Some(id) = &message.tool_call_id {
                value["tool_call_id"] = json!(id);
            }
            if let Some(calls) = &message.tool_calls_echo {
                value["tool_calls"] = json!(calls.iter().map(|c| json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.arguments}})).collect::<Vec<_>>());
            }
            messages.push(value);
        }
    }
    if let Some(results) = &request.tool_results {
        messages.extend(
            results
                .iter()
                .map(|r| json!({"role":"tool","tool_call_id":r.tool_call_id,"content":r.content})),
        );
    }
    Ok(messages)
}

pub(crate) fn chat_body(request: &AIRequest, stream: bool) -> Result<Value, AIError> {
    validate_history(request)?;
    let reasoning = effort(request)?;
    let has_tools = request.tools.as_ref().is_some_and(|t| !t.is_empty());
    if request.provider_type == AIProviderType::OpenAI
        && has_tools
        && (request.model == "gpt-6-astra" || reasoning.as_deref() != Some("none"))
    {
        return Err(invalid(
            "This model requires Responses for reasoning with tools; enable OpenAI Responses",
        ));
    }
    // Kimi K3 has no reviewed hosted search on either endpoint. The global
    // web search toggle turns it off for this request instead of failing it.
    let kimi_k3 = request.provider_type == AIProviderType::Kimi
        || (model_studio(request) && request.model == "kimi-k3");
    let messages = chat_messages(request)?;
    let mut body = json!({"model":request.model,"messages":messages,"stream":stream});
    if let Some(max) = request.max_tokens {
        let key = if matches!(
            request.provider_type,
            AIProviderType::OpenAI | AIProviderType::Kimi
        ) {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        body[key] = json!(max);
    }
    if let Some(value) = reasoning {
        body["reasoning_effort"] = json!(value);
    }
    if model_studio(request) && !kimi_k3 && request.web_search.unwrap_or(false) {
        body["enable_search"] = json!(true);
    }
    if let Some(tools) = &request.tools {
        // AeroAgent has optional schema fields: do not falsely claim strict mode.
        body["tools"] = json!(tools.iter().map(|t| json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.parameters}})).collect::<Vec<_>>());
    }
    if stream {
        body["stream_options"] = json!({"include_usage":true});
    }
    // Router/NIM models keep the compatible sampling contract unless the exact
    // endpoint model has a reviewed fixed-sampling requirement (Kimi K3).
    if (model_studio(request)
        || matches!(
            request.provider_type,
            AIProviderType::Nvidia | AIProviderType::OpenRouter
        ))
        && !(request.provider_type == AIProviderType::Nvidia
            && request.model == "moonshotai/kimi-k3")
        && !(model_studio(request) && request.model == "kimi-k3")
    {
        if let Some(value) = request.temperature {
            body["temperature"] = json!(value);
        }
        if let Some(value) = request.top_p {
            body["top_p"] = json!(value);
        }
    }
    Ok(body)
}

/// The conversation in Anthropic's dialect: tool results are blocks of a user
/// message, not messages of their own.
pub(crate) fn anthropic_messages(request: &AIRequest) -> Result<Vec<Value>, AIError> {
    let mut messages: Vec<Value> = Vec::new();
    for message in request
        .messages
        .iter()
        .filter(|m| m.role != "system" && m.role != "developer")
    {
        if message.role == "tool" {
            let id = message
                .tool_call_id
                .as_ref()
                .ok_or_else(|| invalid("Missing tool result ID"))?;
            let block = json!({"type":"tool_result","tool_use_id":id,"content":message.content});
            if let Some(last) = messages
                .last_mut()
                .filter(|m| m["role"] == "user" && m["content"].is_array())
            {
                last["content"].as_array_mut().unwrap().push(block);
            } else {
                messages.push(json!({"role":"user","content":[block]}));
            }
        } else {
            let content = if let Some(turn) = &message.native_turn {
                let value = replay(request, turn)?;
                if !value.is_array() {
                    return Err(invalid("Invalid native Anthropic content"));
                }
                value.clone()
            } else if message.role == "assistant" && message.tool_calls_echo.is_some() {
                // Earlier foreground runs can contain persisted tool records,
                // but never opaque thinking. Keep their call/result pairing.
                let mut blocks = Vec::new();
                if !message.content.is_empty() {
                    blocks.push(json!({"type":"text","text":message.content}));
                }
                for call in message.tool_calls_echo.iter().flatten() {
                    let input: Value = serde_json::from_str(&call.arguments)
                        .map_err(|_| invalid("Invalid historical tool arguments"))?;
                    blocks.push(
                        json!({"type":"tool_use","id":call.id,"name":call.name,"input":input}),
                    );
                }
                json!(blocks)
            } else {
                message.to_anthropic_content()
            };
            messages.push(json!({"role":message.role,"content":content}));
        }
    }
    if let Some(results) = &request.tool_results {
        if !results.is_empty() {
            messages.push(json!({"role":"user","content":results.iter().map(|r| json!({"type":"tool_result","tool_use_id":r.tool_call_id,"content":r.content})).collect::<Vec<_>>()}));
        }
    }
    Ok(messages)
}

enum Entry<'a> {
    Message(&'a crate::ai::ChatMessage),
    /// What one turn's calls returned, in the order of the calls.
    Results(Vec<(&'a crate::ai::ToolCallEcho, &'a str)>),
}

fn gather_results<'a>(
    entries: &mut Vec<Entry<'a>>,
    calls: &'a [crate::ai::ToolCallEcho],
    results: &mut Vec<(&'a str, &'a str)>,
) -> Result<(), AIError> {
    if results.is_empty() {
        return Ok(());
    }
    let mut paired = Vec::new();
    for call in calls {
        if let Some(index) = results.iter().position(|(id, _)| *id == call.id) {
            paired.push((call, results.remove(index).1));
        }
    }
    if !results.is_empty() {
        return Err(invalid("Unexpected tool result"));
    }
    entries.push(Entry::Results(paired));
    Ok(())
}

/// The conversation with each turn's tool results gathered under their calls.
/// Tools run side by side and their results are recorded as they finish, while
/// Gemini and Ollama tell two calls to one function apart by position alone.
fn paired_history(request: &AIRequest) -> Result<Vec<Entry<'_>>, AIError> {
    let mut entries = Vec::new();
    let mut calls: &[crate::ai::ToolCallEcho] = &[];
    let mut results: Vec<(&str, &str)> = Vec::new();
    for message in &request.messages {
        if message.role == "tool" {
            let id = message
                .tool_call_id
                .as_deref()
                .ok_or_else(|| invalid("Missing tool result ID"))?;
            results.push((id, &message.content));
            continue;
        }
        gather_results(&mut entries, calls, &mut results)?;
        calls = message.tool_calls_echo.as_deref().unwrap_or_default();
        entries.push(Entry::Message(message));
    }
    for result in request.tool_results.iter().flatten() {
        results.push((&result.tool_call_id, &result.content));
    }
    gather_results(&mut entries, calls, &mut results)?;
    Ok(entries)
}

fn historical_arguments(call: &crate::ai::ToolCallEcho) -> Result<Value, AIError> {
    tool_arguments(&call.arguments).ok_or_else(|| invalid("Invalid historical tool arguments"))
}

/// The conversation in Gemini's dialect. The results of one turn go back
/// together in a user content, each under the name of the function it answers:
/// Gemini refuses a conversation that ends with a `model` content.
pub(crate) fn gemini_contents(request: &AIRequest) -> Result<Vec<Value>, AIError> {
    let mut contents: Vec<Value> = Vec::new();
    for entry in paired_history(request)? {
        let message = match entry {
            Entry::Message(message) if message.role == "system" => continue,
            Entry::Message(message) => message,
            Entry::Results(results) => {
                let asked = contents.last().map(|turn| turn["parts"].clone());
                let parts: Vec<Value> = results
                    .iter()
                    .map(|(call, text)| {
                        let mut response = json!({"name":call.name,"response":{"result":text}});
                        // Only an id Gemini gave: it does not know ours.
                        if asked
                            .iter()
                            .flat_map(|parts| parts.as_array().into_iter().flatten())
                            .any(|part| part["functionCall"]["id"] == call.id)
                        {
                            response["id"] = json!(call.id);
                        }
                        json!({"functionResponse":response})
                    })
                    .collect();
                contents.push(json!({"role":"user","parts":parts}));
                continue;
            }
        };
        let parts = if let Some(turn) = &message.native_turn {
            replay(request, turn)?["parts"]
                .as_array()
                .cloned()
                .ok_or_else(|| invalid("Invalid native Gemini content"))?
        } else {
            let calls = message.tool_calls_echo.as_deref().unwrap_or_default();
            let mut parts = message.to_gemini_parts();
            if message.content.is_empty() && !calls.is_empty() {
                parts.remove(0);
            }
            for call in calls {
                let args = historical_arguments(call)?;
                parts.push(json!({"functionCall":{"name":call.name,"args":args}}));
            }
            parts
        };
        let role = if message.role == "user" {
            "user"
        } else {
            "model"
        };
        contents.push(json!({"role":role,"parts":parts}));
    }
    Ok(contents)
}

/// The conversation in the dialect of Ollama's `/api/chat`: arguments are an
/// object, and a result names the tool it comes from.
pub(crate) fn ollama_messages(request: &AIRequest) -> Result<Vec<Value>, AIError> {
    let mut messages = Vec::new();
    for entry in paired_history(request)? {
        match entry {
            Entry::Message(message) => {
                if let Some(turn) = &message.native_turn {
                    messages.push(replay(request, turn)?.clone());
                    continue;
                }
                let mut value = message.to_ollama_json();
                if let Some(calls) = &message.tool_calls_echo {
                    let calls = calls
                        .iter()
                        .map(|call| {
                            let arguments = historical_arguments(call)?;
                            Ok(json!({"function":{"name":call.name,"arguments":arguments}}))
                        })
                        .collect::<Result<Vec<_>, AIError>>()?;
                    value["tool_calls"] = json!(calls);
                }
                messages.push(value);
            }
            Entry::Results(results) => {
                messages.extend(results.iter().map(
                    |(call, text)| json!({"role":"tool","tool_name":call.name,"content":text}),
                ))
            }
        }
    }
    Ok(messages)
}

/// A Chat Completions answer, whole or in pieces. What has to go back with its
/// calls stays beside them: DeepSeek and Kimi refuse a call that comes back
/// without the thinking before it, Gemini one without its signature.
///
/// Every gateway has its own field for that signature, so a call keeps all the
/// fields its server gave it. A message does not: there a server also writes
/// notes for the reader, and Mistral refuses a field it does not know.
#[derive(Default)]
pub(crate) struct ChatTurn {
    content: String,
    thinking: Option<(&'static str, String)>,
    details: Vec<Value>,
    /// The calls by their place, without what `finish` writes.
    calls: std::collections::BTreeMap<u64, Value>,
}

/// The pieces of a delta that say something, each with the place of its call.
pub(crate) fn call_places(delta: &[Value]) -> impl Iterator<Item = (u64, &Value)> {
    let said = delta.iter().filter(|call| !empty_call(call));
    said.filter_map(|call| Some((call["index"].as_u64()?, call)))
}

/// Whether a call, or a piece of one, says nothing but its place.
pub(crate) fn empty_call(call: &Value) -> bool {
    let mut said = json!({});
    keep_fields(&mut said, call, &["index", "type", "function"]);
    keep_fields(&mut said, &call["function"], &[]);
    said == json!({})
}

/// Adds a streamed piece of `reasoning_details` to the block it belongs to, as
/// the client of OpenRouter does. A signature closes its text; what is encrypted
/// or of a kind not known here is always whole.
fn join_detail(details: &mut Vec<Value>, piece: &Value) {
    let field = match piece["type"].as_str() {
        Some("reasoning.text") => "text",
        Some("reasoning.summary") => "summary",
        _ => return details.push(piece.clone()),
    };
    // Two blocks can follow each other: another id or index is another block.
    let differs = |last: &Value, field: &str| {
        !last[field].is_null() && !piece[field].is_null() && last[field] != piece[field]
    };
    let open = |last: &&mut Value| {
        let signature = last["signature"].as_str().unwrap_or_default();
        let another = differs(last, "id") || differs(last, "index");
        last["type"] == piece["type"] && signature.is_empty() && !another
    };
    let Some(last) = details.last_mut().filter(open) else {
        return details.push(piece.clone());
    };
    let text = |detail: &Value| detail[field].as_str().unwrap_or_default().to_owned();
    let joined = text(last) + &text(piece);
    keep_fields(last, piece, &[field]);
    last[field] = json!(joined);
}

/// Adds to `kept` the fields of `sent` that say something. A later piece can
/// repeat a field, but not take it back.
fn keep_fields(kept: &mut Value, sent: &Value, except: &[&str]) {
    for (name, value) in sent.as_object().into_iter().flatten() {
        if !except.contains(&name.as_str()) && !value.is_null() && value != "" {
            kept[name] = value.clone();
        }
    }
}

impl ChatTurn {
    /// A whole message. Its calls go by their order, whatever index they say.
    pub(crate) fn add_whole(&mut self, message: &Value) {
        self.add_text(message);
        let details = message["reasoning_details"].as_array();
        self.details.extend(details.into_iter().flatten().cloned());
        let calls = message["tool_calls"].as_array().into_iter().flatten();
        (0..)
            .zip(calls.filter(|call| !empty_call(call)))
            .for_each(|(place, call)| self.add_call(place, call));
    }

    pub(crate) fn add_delta(&mut self, delta: &Value) {
        self.add_text(delta);
        let details = delta["reasoning_details"].as_array();
        for piece in details.into_iter().flatten() {
            join_detail(&mut self.details, piece);
        }
    }

    /// The pieces of the calls of a delta, which [`add_delta`](Self::add_delta)
    /// leaves out: their places are known once the reply is over.
    pub(crate) fn add_calls(&mut self, delta: &[Value]) {
        call_places(delta).for_each(|(place, call)| self.add_call(place, call));
    }

    fn add_call(&mut self, place: u64, call: &Value) {
        let empty = || json!({"function":{}});
        let kept = self.calls.entry(place).or_insert_with(empty);
        keep_fields(kept, call, &["index", "id", "type", "function"]);
        let function = &call["function"];
        keep_fields(&mut kept["function"], function, &["name", "arguments"]);
    }

    fn add_text(&mut self, message: &Value) {
        self.content += message["content"].as_str().unwrap_or_default();
        for field in ["reasoning_content", "reasoning"] {
            if let Some(text) = message[field].as_str().filter(|text| !text.is_empty()) {
                // A server can write the same thinking under both names.
                let (name, thinking) = self.thinking.get_or_insert((field, String::new()));
                if *name == field {
                    thinking.push_str(text);
                }
            }
        }
    }

    /// The turn `calls` belong to; nothing without calls. A call the server gave
    /// no id of its own gets one here: nine letters and digits, the only form
    /// Mistral takes.
    pub(crate) fn finish(
        &self,
        request: &AIRequest,
        calls: Option<&mut Vec<AIToolCall>>,
    ) -> Option<NativeTurn> {
        let calls = calls.filter(|calls| !calls.is_empty())?;
        let mut ids = std::collections::BTreeSet::new();
        let mut echoes = Vec::new();
        for (call, kept) in calls.iter_mut().zip(self.calls.values()) {
            if call.id.is_empty() || ids.contains(&call.id) {
                call.id = uuid::Uuid::new_v4().simple().to_string()[..9].to_owned();
            }
            ids.insert(call.id.clone());
            let mut echo = kept.clone();
            echo["id"] = json!(call.id);
            echo["type"] = json!("function");
            echo["function"]["name"] = json!(call.name);
            echo["function"]["arguments"] = json!(call.arguments.to_string());
            echoes.push(echo);
        }
        let mut message = json!({"role":"assistant","content":self.content,"tool_calls":echoes});
        if let Some((field, thinking)) = &self.thinking {
            message[*field] = json!(thinking);
        }
        if !self.details.is_empty() {
            message["reasoning_details"] = json!(self.details);
        }
        capture(request, message)
    }
}

/// An Ollama answer, whole or in pieces. What the model wrote, thought and
/// called goes back to it as it was, beside the results.
#[derive(Default)]
pub(crate) struct OllamaTurn {
    content: String,
    thinking: String,
    calls: Vec<Value>,
}

impl OllamaTurn {
    pub(crate) fn add(&mut self, message: &Value) {
        self.content += message["content"].as_str().unwrap_or_default();
        self.thinking += message["thinking"].as_str().unwrap_or_default();
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            let Some(name) = call["function"]["name"].as_str() else {
                continue;
            };
            let id = match call["id"].as_str().filter(|id| !id.is_empty()) {
                Some(id) => id.to_owned(),
                None => format!("ollama_{name}_{}", self.calls.len() + 1),
            };
            let mut call = call.clone();
            call["id"] = json!(id);
            if call["function"]["arguments"].is_null() {
                call["function"]["arguments"] = json!({});
            }
            self.calls.push(call);
        }
    }

    /// The calls to run and the turn they belong to; nothing without calls.
    pub(crate) fn finish(
        &mut self,
        request: &AIRequest,
    ) -> (Option<Vec<AIToolCall>>, Option<NativeTurn>) {
        let turn = std::mem::take(self);
        if turn.calls.is_empty() {
            return (None, None);
        }
        let calls = turn
            .calls
            .iter()
            .map(|call| AIToolCall {
                id: call["id"].as_str().unwrap_or_default().to_owned(),
                name: tool_name(&call["function"]),
                arguments: call["function"]["arguments"].clone(),
            })
            .collect();
        let mut message =
            json!({"role":"assistant","content":turn.content,"tool_calls":turn.calls});
        if !turn.thinking.is_empty() {
            message["thinking"] = json!(turn.thinking);
        }
        (Some(calls), capture(request, message))
    }
}

/// The tool calls in the parts of a Gemini answer, and the answer itself for
/// the next request: the `thoughtSignature` beside a call has to go back with
/// it, or the models that think refuse the tool's result.
pub(crate) fn gemini_turn(
    request: &AIRequest,
    mut parts: Vec<Value>,
) -> (Option<Vec<AIToolCall>>, Option<NativeTurn>) {
    parts.retain(|part| part["thought"] != true);
    let calls: Vec<AIToolCall> = parts
        .iter()
        .filter_map(|part| part.get("functionCall"))
        .enumerate()
        .filter_map(|(index, call)| {
            let name = call["name"].as_str()?;
            Some(AIToolCall {
                id: match call["id"].as_str().filter(|id| !id.is_empty()) {
                    Some(id) => id.to_owned(),
                    None => format!("gemini_{name}_{}", index + 1),
                },
                name: name.to_owned(),
                // Left out for a function called without arguments.
                arguments: call.get("args").cloned().unwrap_or_else(|| json!({})),
            })
        })
        .collect();
    if calls.is_empty() {
        return (None, None);
    }
    let ids: Vec<Value> = calls.iter().map(|call| json!({"id":call.id})).collect();
    let turn = capture(request, json!({"parts":parts,"tool_calls":ids}));
    (Some(calls), turn)
}

/// Refuses a call of Claude without a name or an id. Its result could not be told
/// apart, and the turn that goes back would wait for it.
pub(crate) fn names_its_call(block: &Value) -> Result<(), String> {
    let missing = |field: &str| block[field].as_str().unwrap_or_default().is_empty();
    if missing("name") || missing("id") {
        return Err(
            "Claude asked for a tool without its name or its id, so no tool was run".into(),
        );
    }
    Ok(())
}

/// Writes the arguments of a call of Claude as the object its tool runs with:
/// those `streamed`, else those of the block.
pub(crate) fn claude_input(block: &mut Value, streamed: &str) -> Result<(), String> {
    names_its_call(block)?;
    let tool = tool_name(block);
    let input = if streamed.trim().is_empty() {
        arguments_text(&tool, "", &block["input"])?
    } else {
        streamed.to_owned()
    };
    block["input"] = whole_arguments(&tool, &input)?;
    Ok(())
}

/// The answer of an older Claude model, which `ai` and `ai_stream` read on their
/// own, as it goes back with the results: its blocks as they came, the signed
/// thinking included. Nothing without calls.
pub(crate) fn claude_turn(request: &AIRequest, mut blocks: Vec<Value>) -> Option<NativeTurn> {
    // Claude can write a text of nothing or of spaces only, but refuses it back.
    blocks.retain(|block| {
        let text = block["text"].as_str().unwrap_or_default();
        block["type"] != "text" || !text.trim().is_empty()
    });
    let calls = blocks.iter().any(|block| block["type"] == "tool_use");
    calls.then(|| capture(request, json!(blocks))).flatten()
}

/// The Anthropic beta that adds `thinking.block_binding`, refused without it.
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

/// The models of [`ANTHROPIC_NATIVE_MODELS`] that tie their thinking to what
/// came before it. The others do not check, so their request stays as it was.
const THINKING_BOUND_MODELS: &[&str] = &[
    "claude-fable-5-2",
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-fable-5-1",
    "claude-opus-5-5",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
];

/// Whether the messages hold thinking that goes back to Claude.
fn sends_thinking_back(messages: &[Value]) -> bool {
    messages
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .any(|block| {
            matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
        })
}

pub(crate) fn anthropic_body(request: &AIRequest, stream: bool) -> Result<Value, AIError> {
    validate_history(request)?;
    let messages = anthropic_messages(request)?;
    let thinking_back = sends_thinking_back(&messages);
    let system = request
        .messages
        .iter()
        .filter(|m| m.role == "system" || m.role == "developer")
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut body = json!({"model":request.model,"messages":messages,"max_tokens":request.max_tokens.unwrap_or(4096),"stream":stream,"thinking":{"type":"adaptive","display":"summarized"}});
    if thinking_back && THINKING_BOUND_MODELS.contains(&request.model.as_str()) {
        // Claude ties its thinking to the tools of the request that produced it,
        // and answers 400 when it comes back under another list. `tool_search`
        // loads tools in the middle of a turn, so the older thinking is left out.
        body["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior":"drop_block"});
    }
    if !system.is_empty() {
        body["system"] =
            json!([{"type":"text","text":system,"cache_control":{"type":"ephemeral"}}]);
    }
    if let Some(value) = effort(request)? {
        body["output_config"] = json!({"effort":value});
    }
    if let Some(tools) = &request.tools {
        let mut tools = tools
            .iter()
            .map(|t| json!({"name":t.name,"description":t.description,"input_schema":t.parameters}))
            .collect::<Vec<_>>();
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = json!({"type":"ephemeral"});
        }
        body["tools"] = json!(tools);
    }
    Ok(body)
}

pub(crate) fn parse(request: &AIRequest, value: &Value) -> Result<AIResponse, AIError> {
    if !value["error"].is_null() {
        return Err(AIError::Api(error_detail(
            &value.to_string(),
            request.api_key.as_deref(),
        )));
    }
    let anthropic = modern_anthropic(request);
    let (payload, reason) = if anthropic {
        (
            value
                .get("content")
                .filter(|v| v.is_array())
                .ok_or_else(|| invalid("Missing Anthropic content"))?,
            value["stop_reason"].as_str(),
        )
    } else {
        (
            value
                .pointer("/choices/0/message")
                .filter(|v| v.is_object())
                .ok_or_else(|| invalid("Missing assistant message"))?,
            value
                .pointer("/choices/0/finish_reason")
                .and_then(Value::as_str),
        )
    };
    let complete = complete_reason(reason);
    let mut content = String::new();
    let mut calls = Vec::new();
    if anthropic {
        for block in payload.as_array().unwrap() {
            if block["type"] == "text" {
                content.push_str(block["text"].as_str().unwrap_or(""));
            }
            if block["type"] == "tool_use" {
                calls.push(AIToolCall {
                    id: block["id"]
                        .as_str()
                        .ok_or_else(|| invalid("Missing tool ID"))?
                        .to_owned(),
                    name: block["name"]
                        .as_str()
                        .ok_or_else(|| invalid("Missing tool name"))?
                        .to_owned(),
                    arguments: block["input"].clone(),
                });
            }
        }
    } else {
        content = payload["content"]
            .as_str()
            .or_else(|| payload["refusal"].as_str())
            .unwrap_or("")
            .to_owned();
        if let Some(tools) = payload["tool_calls"].as_array() {
            for tool in tools {
                calls.push(AIToolCall {
                    id: tool["id"]
                        .as_str()
                        .ok_or_else(|| invalid("Missing tool ID"))?
                        .to_owned(),
                    name: tool["function"]["name"]
                        .as_str()
                        .ok_or_else(|| invalid("Missing tool name"))?
                        .to_owned(),
                    arguments: tool_arguments(
                        tool["function"]["arguments"]
                            .as_str()
                            .ok_or_else(|| invalid("Invalid tool arguments JSON"))?,
                    )
                    .ok_or_else(|| invalid("Invalid tool arguments JSON"))?,
                });
            }
        }
    }
    let mut ids = std::collections::BTreeSet::new();
    for call in &calls {
        if call.id.is_empty() || call.name.is_empty() || !ids.insert(&call.id) {
            return Err(invalid("Missing or duplicate native tool identity"));
        }
        if !call.arguments.is_object() {
            return Err(invalid("Native tool arguments must be an object"));
        }
    }
    if !complete {
        content.push_str(&format!(
            "\n\n[incomplete: {}]",
            reason.unwrap_or("missing stop reason")
        ));
    }
    let usage = &value["usage"];
    let count = |key: &str| usage[key].as_u64().and_then(|v| u32::try_from(v).ok());
    let input = count(if anthropic {
        "input_tokens"
    } else {
        "prompt_tokens"
    });
    let output = count(if anthropic {
        "output_tokens"
    } else {
        "completion_tokens"
    });
    Ok(AIResponse {
        native_turn: if complete {
            capture(request, payload.clone())
        } else {
            None
        },
        content,
        model: request.model.clone(),
        tokens_used: input.zip(output).map(|(a, b)| a.saturating_add(b)),
        input_tokens: input,
        output_tokens: output,
        finish_reason: reason.map(str::to_owned),
        tool_calls: (complete && !calls.is_empty()).then_some(calls),
        cache_creation_input_tokens: count("cache_creation_input_tokens"),
        cache_read_input_tokens: count("cache_read_input_tokens"),
    })
}

/// The provider's own error text: the JSON error message when there is one,
/// otherwise the body.
fn error_message(body: &str) -> String {
    let message = serde_json::from_str::<Value>(body).ok().and_then(|value| {
        value
            .pointer("/error/message")
            .or_else(|| value.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    message.unwrap_or_else(|| body.trim().to_owned())
}

/// The start of that text, with credentials scrubbed.
fn error_detail(body: &str, key: Option<&str>) -> String {
    crate::ai::provider_error_text(&error_message(body), key, 500)
}

/// POST to the provider's native endpoint with its authentication headers.
fn post(
    client: &reqwest::Client,
    request: &AIRequest,
    body: &Value,
) -> Result<reqwest::RequestBuilder, AIError> {
    crate::ai::validate_provider_endpoint(&request.provider_type, &request.base_url)?;
    let anthropic = modern_anthropic(request);
    let url = if anthropic {
        crate::ai::anthropic_messages_url(&request.base_url)
    } else {
        format!(
            "{}/chat/completions",
            request.base_url.trim_end_matches('/')
        )
    };
    let mut builder = client.post(url);
    if anthropic {
        builder = crate::ai::with_anthropic_auth(
            builder,
            request.api_key.as_ref().ok_or(AIError::MissingApiKey)?,
        );
        if body["thinking"].get("block_binding").is_some() {
            builder = builder.header("anthropic-beta", THINKING_BINDING_BETA);
        }
    } else if let Some(key) = &request.api_key {
        builder = builder.bearer_auth(key);
    }
    if request.provider_type == AIProviderType::OpenRouter {
        // App attribution OpenRouter asks for, as the legacy adapter sends.
        builder = builder
            .header("HTTP-Referer", "https://aeroftp.app")
            .header("X-Title", "AeroFTP");
    }
    Ok(builder.json(body))
}

pub(crate) async fn call(
    client: &reqwest::Client,
    request: &AIRequest,
) -> Result<AIResponse, AIError> {
    let body = if modern_anthropic(request) {
        anthropic_body(request, false)?
    } else {
        chat_body(request, false)?
    };
    let response = post(client, request, &body)?.send().await?;
    let status = response.status();
    // Read the status before the body is parsed: an HTML error page is a
    // provider error with its own text, not a JSON decoding failure.
    let limit = if status.is_success() {
        crate::ai::MAX_JSON_BODY_BYTES
    } else {
        crate::ai::MAX_ERROR_BODY_BYTES
    };
    let text = crate::ai::read_response_text_bounded(response, limit)
        .await
        .map_err(|error| {
            if status.is_success() {
                error
            } else {
                AIError::Api(format!("[{status}] {error}"))
            }
        })?;
    if !status.is_success() {
        return Err(AIError::Api(format!(
            "[{status}] {}",
            error_detail(&text, request.api_key.as_deref())
        )));
    }
    let value: Value = serde_json::from_str(&text).map_err(|_| {
        invalid(&format!(
            "Provider returned invalid JSON: {}",
            error_detail(&text, request.api_key.as_deref())
        ))
    })?;
    parse(request, &value)
}

#[derive(Default)]
pub(crate) struct StreamState {
    message: Value,
    blocks: std::collections::BTreeMap<u64, Value>,
    partial_json: std::collections::BTreeMap<u64, String>,
    open_blocks: std::collections::BTreeSet<u64>,
    /// The tool whose arguments ended before they were whole.
    cut_tool: Option<String>,
    reason: Option<String>,
    usage: Value,
    pub(crate) complete: bool,
    bytes: usize,
}

// Preserve unknown provider fields as well as reasoning_content. Indexed tool
// deltas are folded into the original assistant-message shape, never UI text.
fn merge_delta(target: &mut Value, delta: &Value) -> Result<(), String> {
    match delta {
        Value::Object(fields) => {
            if target.is_null() {
                *target = json!({});
            }
            let object = target
                .as_object_mut()
                .ok_or("Inconsistent assistant delta")?;
            for (key, value) in fields {
                if key == "index" {
                    continue;
                }
                let slot = object.entry(key.clone()).or_insert(Value::Null);
                // SGLang-style servers repeat every field with null once it is
                // set ("role": null after "assistant"): null carries nothing.
                if value.is_null() {
                    continue;
                }
                if key == "reasoning_details" {
                    // OpenRouter defines this as an ordered sequence of detail
                    // chunks, not tool-call fragments. Preserve complete objects
                    // (including optional index, repeated IDs, format and signed
                    // data) exactly as received for the next request.
                    let items = value.as_array().ok_or("Invalid reasoning details")?;
                    if !items.iter().all(Value::is_object) {
                        return Err("Invalid reasoning detail chunk".into());
                    }
                    if slot.is_null() {
                        *slot = json!([]);
                    }
                    slot.as_array_mut()
                        .ok_or("Inconsistent reasoning details")?
                        .extend(items.iter().cloned());
                } else if matches!(key.as_str(), "role" | "type" | "id" | "name") {
                    // Identity fields arrive whole and may be repeated in later
                    // chunks: keep the first value, never concatenate, and
                    // refuse a different one.
                    let unset = |v: &Value| v.is_null() || v.as_str() == Some("");
                    if unset(slot) {
                        *slot = value.clone();
                    } else if !unset(value) && slot != value {
                        return Err("Conflicting assistant delta identity".into());
                    }
                } else {
                    merge_delta(slot, value)?;
                }
            }
        }
        Value::Array(items) => {
            if target.is_null() {
                *target = json!([]);
            }
            let array = target.as_array_mut().ok_or("Inconsistent array delta")?;
            for item in items {
                let index = item
                    .get("index")
                    .and_then(Value::as_u64)
                    .ok_or("Unindexed assistant array delta")? as usize;
                if index > 1024 {
                    return Err("Excessive assistant delta index".into());
                }
                while array.len() <= index {
                    array.push(Value::Null);
                }
                merge_delta(&mut array[index], item)?;
            }
        }
        Value::String(text) => {
            if target.is_null() {
                *target = json!(text);
            } else if let Some(existing) = target.as_str() {
                *target = json!(format!("{existing}{text}"));
            } else {
                return Err("Inconsistent text delta".into());
            }
        }
        Value::Null => {}
        _ => {
            if !target.is_null() && target != delta {
                return Err("Conflicting opaque delta".into());
            }
            *target = delta.clone();
        }
    }
    Ok(())
}

impl StreamState {
    /// [`claude_turn`] of the streamed blocks, once they are all there.
    pub(crate) fn claude_turn(&self, request: &AIRequest) -> Option<NativeTurn> {
        let blocks = self.blocks.values().cloned().collect();
        self.complete
            .then(|| claude_turn(request, blocks))
            .flatten()
    }

    /// An error when the stream was too heavy to keep its turn and has `calls`:
    /// [`fits_history`] cannot weigh a turn that is not there.
    pub(crate) fn holds_calls(&self, calls: Option<&Vec<AIToolCall>>) -> Result<(), AIError> {
        if self.bytes > HISTORY_LIMIT && calls.is_some_and(|calls| !calls.is_empty()) {
            return Err(too_heavy());
        }
        Ok(())
    }

    /// Returns display text and summarized thinking; opaque state stays private.
    pub(crate) fn ingest(
        &mut self,
        event: &Value,
        anthropic: bool,
    ) -> Result<(String, String), String> {
        self.bytes += event.to_string().len();
        if self.bytes > HISTORY_LIMIT {
            return Err("Native stream exceeds 16 MiB".into());
        }
        if !event["error"].is_null() || event["type"] == "error" {
            // Whole: the stream scrubs it, and only then cuts it.
            return Err(format!(
                "Provider stream failed: {}",
                error_message(&event.to_string())
            ));
        }
        let mut text = String::new();
        let mut thinking = String::new();
        if anthropic {
            let index = event["index"].as_u64().unwrap_or(0);
            match event["type"].as_str().unwrap_or("") {
                "message_start" => {
                    self.usage = event["message"]["usage"].clone();
                }
                "content_block_start" => {
                    if !self.open_blocks.insert(index) || self.blocks.contains_key(&index) {
                        return Err("Duplicate content block".into());
                    }
                    let block = event["content_block"].clone();
                    if block["type"] == "text" {
                        text = block["text"].as_str().unwrap_or("").to_owned();
                    }
                    self.blocks.insert(index, block);
                }
                "content_block_delta" => {
                    if !self.open_blocks.contains(&index) {
                        return Err("Delta outside an open content block".into());
                    }
                    let block = self.blocks.get_mut(&index).ok_or("Missing content block")?;
                    let delta = &event["delta"];
                    let field = match delta["type"].as_str() {
                        Some("text_delta") => "text",
                        Some("thinking_delta") => "thinking",
                        Some("signature_delta") => "signature",
                        Some("input_json_delta") => {
                            self.partial_json.entry(index).or_default().push_str(
                                delta["partial_json"]
                                    .as_str()
                                    .ok_or("Invalid tool JSON delta")?,
                            );
                            return Ok((text, thinking));
                        }
                        _ => {
                            return Err(
                                "Unsupported native content delta; refusing lossy replay".into()
                            )
                        }
                    };
                    let value = delta[field].as_str().ok_or("Invalid content delta")?;
                    let previous = block[field].as_str().unwrap_or("");
                    block[field] = json!(format!("{previous}{value}"));
                    if field == "text" {
                        text = value.to_owned();
                    }
                    if field == "thinking" {
                        thinking = value.to_owned();
                    }
                }
                "content_block_stop" => {
                    if !self.open_blocks.remove(&index) {
                        return Err("Content block stopped without start".into());
                    }
                    let input = self.partial_json.remove(&index).unwrap_or_default();
                    let block = self.blocks.get_mut(&index).ok_or("Missing tool block")?;
                    // What goes back is what the tool runs with. Why it is not
                    // whole comes later, in the stop reason.
                    if block["type"] == "tool_use" && claude_input(block, &input).is_err() {
                        self.cut_tool = Some(tool_name(block));
                    }
                }
                "message_delta" => {
                    self.reason = event["delta"]["stop_reason"].as_str().map(str::to_owned);
                    if let Some(fields) = event["usage"].as_object() {
                        if !self.usage.is_object() {
                            self.usage = json!({});
                        }
                        for (key, value) in fields {
                            self.usage[key] = value.clone();
                        }
                    }
                }
                "message_stop" => {
                    if let Some(error) = self.cut_by_the_limit() {
                        return Err(error);
                    }
                    if self.cut_tool.is_some() && self.open_blocks.is_empty() {
                        return Err("Invalid streamed tool JSON".into());
                    }
                    if !self.open_blocks.is_empty() || self.reason.is_none() {
                        return Err("Incomplete Anthropic message".into());
                    }
                    self.complete = true;
                }
                _ => {}
            }
        } else {
            if let Some(choice) = event.pointer("/choices/0") {
                if let Some(delta) = choice.get("delta") {
                    text = delta["content"]
                        .as_str()
                        .or_else(|| delta["refusal"].as_str())
                        .unwrap_or("")
                        .to_owned();
                    thinking = delta["reasoning_content"].as_str().unwrap_or("").to_owned();
                    merge_delta(&mut self.message, delta)?;
                }
                if let Some(reason) = choice["finish_reason"].as_str() {
                    self.reason = Some(reason.to_owned());
                }
            }
            if event["usage"].is_object() {
                self.usage = event["usage"].clone();
            }
        }
        Ok((text, thinking))
    }

    /// What to say when the token limit fell in the middle of a tool call.
    fn cut_by_the_limit(&self) -> Option<String> {
        if self.reason.as_deref() != Some("max_tokens") {
            return None;
        }
        let tool = self.cut_tool.clone().or_else(|| {
            let open = self.open_blocks.iter();
            open.filter_map(|index| self.blocks.get(index))
                .find(|block| block["type"] == "tool_use")
                .map(tool_name)
        })?;
        Some(format!(
            "The reply reached its token limit while it was writing the call to {tool}, so the call was not run. Raise Max Response Length in the AI settings, or ask for smaller steps."
        ))
    }

    /// The connection closed without a terminal marker. Some Chat servers end
    /// that way after the finish_reason chunk; as the legacy reader did, a
    /// text-only answer that finished with "stop" is accepted. Any other
    /// reason ("tool_calls" whose deltas never came, "length") and any tool
    /// call still need [DONE], and an Anthropic message still needs
    /// message_stop.
    pub(crate) fn end_of_stream(&mut self, anthropic: bool) {
        let no_tool_calls = self.message["tool_calls"]
            .as_array()
            .is_none_or(|calls| calls.is_empty());
        if !anthropic && self.reason.as_deref() == Some("stop") && no_tool_calls {
            self.complete = true;
        }
    }

    pub(crate) fn finish(&self, request: &AIRequest) -> Result<AIResponse, AIError> {
        if !self.complete {
            return Err(invalid("Stream ended before provider completion"));
        }
        let value = if modern_anthropic(request) {
            json!({"content":self.blocks.values().collect::<Vec<_>>(),"stop_reason":self.reason,"usage":self.usage})
        } else {
            if self.reason.is_none() {
                return Err(invalid("Missing stream finish reason"));
            }
            json!({"choices":[{"message":self.message,"finish_reason":self.reason}],"usage":self.usage})
        };
        parse(request, &value)
    }
}

pub(crate) async fn stream(
    client: &reqwest::Client,
    request: &AIRequest,
    sink: &dyn crate::ai_core::EventSink,
    stream_id: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use crate::ai_stream::StreamChunk;
    use futures_util::StreamExt;
    use std::sync::atomic::Ordering;
    let anthropic = modern_anthropic(request);
    let body = if anthropic {
        anthropic_body(request, true)?
    } else {
        chat_body(request, true)?
    };
    let builder = post(client, request, &body)?;
    let response = tokio::select! {
        biased;
        _ = crate::ai_stream::wait_for_cancel(cancel) => return Ok(()),
        result = builder.send() => result?,
    };
    let status = response.status();
    if !status.is_success() {
        let text = tokio::select! {
            biased;
            _ = crate::ai_stream::wait_for_cancel(cancel) => return Ok(()),
            text = crate::ai::read_response_text_bounded(response, crate::ai::MAX_ERROR_BODY_BYTES) => text,
        };
        let text = text.map_err(|error| format!("Provider HTTP {status}: {error}"))?;
        return Err(format!(
            "Provider HTTP {status}: {}",
            error_detail(&text, request.api_key.as_deref())
        )
        .into());
    }
    let mut budget =
        crate::ai::StreamReplyBudget::from_response(&response, crate::ai::MAX_STREAM_BODY_BYTES)?;
    let mut bytes = response.bytes_stream();
    let mut buffer = Vec::new();
    let mut state = StreamState::default();
    loop {
        let next = tokio::select! {
            biased;
            _ = crate::ai_stream::wait_for_cancel(cancel) => return Ok(()),
            next = bytes.next() => next,
        };
        let ended = next.is_none();
        match next {
            Some(next) => {
                let next = next?;
                budget.add(next.len())?;
                buffer.extend_from_slice(&next);
                if buffer.len() > 16 * 1024 * 1024 {
                    return Err("Native SSE frame exceeds 16 MiB".into());
                }
            }
            // The last event may lack its trailing newline.
            None if !buffer.is_empty() => buffer.push(b'\n'),
            None => {}
        }
        while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
            let line = String::from_utf8(buffer.drain(..=end).collect())?;
            let Some(data) = line.trim().strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" && !anthropic {
                state.complete = true;
                break;
            }
            let event: Value = serde_json::from_str(data)?;
            let (content, thinking) = state.ingest(&event, anthropic)?;
            if !content.is_empty() || !thinking.is_empty() {
                sink.emit_stream_chunk(
                    stream_id,
                    &StreamChunk {
                        native_turn: None,
                        content,
                        done: false,
                        tool_calls: None,
                        input_tokens: None,
                        output_tokens: None,
                        thinking: (!thinking.is_empty()).then_some(thinking),
                        thinking_done: None,
                        cache_creation_input_tokens: None,
                        cache_read_input_tokens: None,
                    },
                );
            }
        }
        if state.complete {
            break;
        }
        if ended {
            // The limit is the reason even when the last event never came.
            if let Some(error) = state.cut_by_the_limit() {
                return Err(error.into());
            }
            state.end_of_stream(anthropic);
            break;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    let result = state.finish(request)?;
    sink.emit_stream_chunk(
        stream_id,
        &StreamChunk {
            native_turn: result.native_turn,
            content: if !complete_reason(result.finish_reason.as_deref()) {
                format!(
                    "\n\n[incomplete: {}]",
                    result
                        .finish_reason
                        .as_deref()
                        .unwrap_or("missing stop reason")
                )
            } else {
                String::new()
            },
            done: true,
            tool_calls: result.tool_calls,
            input_tokens: result.input_tokens,
            output_tokens: result.output_tokens,
            thinking: None,
            thinking_done: Some(true),
            cache_creation_input_tokens: result.cache_creation_input_tokens,
            cache_read_input_tokens: result.cache_read_input_tokens,
        },
    );
    Ok(())
}

#[cfg(test)]
#[path = "ai_native_tests.rs"]
mod tests;
