// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! How many tokens a reply of the CLI agent may use.
//!
//! The app answers the same question in
//! `src/components/DevTools/aiChatMaxTokens.ts`: both run
//! `src/shared/max-tokens-cases.json`, so a rule changed on one side only turns
//! the other side's test red.

use crate::ai::{address_to_compare, AIProviderType};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

/// What the settings write until the user sets something else, both in the
/// general field and on a model whose limit nobody knows, and what the CLI agent
/// asks for when nothing else says.
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

/// The most asked for when the user set nothing. A reply that is not streamed
/// has ten minutes, and the longest ones the models allow do not fit in them.
const MAX_UNASKED: u32 = 32_000;

/// The least a reply gets when the prompt fills the window by our estimate,
/// which counts more tokens than there are: refusing here would stop chats that
/// work.
const MIN_REPLY: u32 = 1024;

/// What the catalog said of Gemini 2.5 before, as the settings still hold it.
fn was_filled_in(model: &str, saved: u32) -> bool {
    saved == 8192 && matches!(model, "gemini-2.5-flash" | "gemini-2.5-pro")
}

#[derive(Deserialize)]
struct ModelLimits {
    output: u32,
    context: u32,
}

/// The limits of the app's model registry (`src/types/aiModelRegistry.ts`).
static MODEL_LIMITS: LazyLock<HashMap<String, ModelLimits>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Table {
        models: HashMap<String, ModelLimits>,
    }
    serde_json::from_str::<Table>(include_str!("../../src/shared/model-token-limits.json"))
        .expect("model-token-limits.json is part of the build")
        .models
});

/// What the settings of the app say about one model.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SavedLimits {
    /// Max Tokens as saved on the model.
    pub saved: Option<u32>,
    /// The user wrote it in the model editor.
    pub chosen: bool,
    /// The output ceiling the provider gave for this model.
    pub ceiling: Option<u32>,
    /// Max Response Length of the general settings.
    pub general: Option<u32>,
    /// The user wrote it in the settings.
    pub general_chosen: bool,
    /// The context window saved on the model.
    pub context: Option<u32>,
    /// The user wrote it in the model editor.
    pub context_chosen: bool,
    /// The context window the provider gave for this model.
    pub server_context: Option<u32>,
    /// The provider told what this model can do, so the catalog does not count.
    pub server_read: bool,
}

fn positive(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .filter(|number| *number > 0)
}

fn host(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

impl SavedLimits {
    /// Read the limits of `model` from the saved AI settings. The model has to
    /// belong to the provider in use, `provider_id` when it came from those
    /// settings. A key from the environment has none: then it is an active
    /// provider of the same type at the same address. The same name behind
    /// another endpoint can have other limits.
    pub fn from_settings(
        settings: &Value,
        provider_id: Option<&str>,
        provider_type: &AIProviderType,
        base_url: &str,
        model: &str,
    ) -> Self {
        let here = address_to_compare(provider_type, base_url);
        let same_endpoint = |id: &Value| {
            if let Some(chosen) = provider_id {
                return id == chosen;
            }
            settings["providers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|provider| provider["id"] == *id && provider["isEnabled"] == true)
                .any(|provider| {
                    AIProviderType::deserialize(&provider["type"])
                        .is_ok_and(|saved_type| saved_type == *provider_type)
                        && address_to_compare(
                            provider_type,
                            provider["baseUrl"].as_str().unwrap_or(""),
                        ) == here
                })
        };
        let entry = settings["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["name"] == model && same_endpoint(&entry["providerId"]))
            .unwrap_or(&Value::Null);
        Self {
            saved: positive(&entry["maxTokens"]),
            chosen: entry["maxTokensChosen"] == true,
            ceiling: positive(&entry["providerCapabilities"]["maxTokens"]),
            general: positive(&settings["advancedSettings"]["maxTokens"]),
            general_chosen: settings["advancedSettings"]["maxTokensChosen"] == true,
            context: positive(&entry["maxContextTokens"]),
            context_chosen: entry["maxContextTokensChosen"] == true,
            server_context: positive(&entry["providerCapabilities"]["maxContextTokens"]),
            server_read: entry["providerCapabilities"].is_object(),
        }
    }
}

/// The hosts whose documentation says that a high maximum has no cost of its
/// own: they count the tokens written. OpenRouter, OpenAI, Kimi and Cerebras
/// hold the whole maximum against the credit or the rate limit and can refuse
/// the request, and the other providers do not say.
fn counts_written_tokens(provider_type: &AIProviderType, base_url: &str) -> bool {
    let official = match provider_type {
        AIProviderType::Anthropic => "api.anthropic.com",
        AIProviderType::Google => "generativelanguage.googleapis.com",
        _ => return false,
    };
    host(base_url).as_deref() == Some(official)
}

/// The model first, then the general setting, then [`DEFAULT_MAX_TOKENS`]. The
/// figure of the catalog is used by itself only while the user has set neither,
/// and only where a high maximum is never refused.
pub fn resolve_max_tokens(
    provider_type: &AIProviderType,
    base_url: &str,
    model: &str,
    limits: &SavedLimits,
) -> u32 {
    let table = MODEL_LIMITS.get(model).map(|known| known.output);
    // Behind a custom address the same name can be another model with other limits.
    let custom = *provider_type == AIProviderType::Custom;
    let known = table
        .filter(|_| !custom)
        .into_iter()
        .chain(limits.ceiling)
        .min();
    let under_known = |value: u32| known.map_or(value, |known| value.min(known));
    if let Some(saved) = limits.saved {
        // Models saved before the mark was kept have none: there the value has to tell.
        let filled_in = !limits.chosen
            && (Some(saved) == table
                || Some(saved) == limits.ceiling
                || was_filled_in(model, saved)
                || ((custom || table.is_none()) && saved == DEFAULT_MAX_TOKENS));
        if !filled_in {
            return under_known(saved);
        }
    }
    let general = limits.general.unwrap_or(DEFAULT_MAX_TOKENS);
    // Settings saved before the mark was kept have none: there the value has to tell.
    let general_chosen =
        limits.general.is_some() && (limits.general_chosen || general != DEFAULT_MAX_TOKENS);
    match known {
        Some(known) if !general_chosen && counts_written_tokens(provider_type, base_url) => {
            known.min(MAX_UNASKED)
        }
        _ => under_known(general),
    }
}

/// The context window of a model: the smaller of the saved one and the
/// catalog's, or `None` when neither says. For a model read from its provider
/// it is the saved one, as in the app. The catalog says nothing of a model
/// behind a custom address: there its figure, saved by the app when the model
/// was added, counts only when the user or the server gave it too.
pub fn context_tokens(
    provider_type: &AIProviderType,
    model: &str,
    limits: &SavedLimits,
) -> Option<u32> {
    let table = MODEL_LIMITS.get(model).map(|known| known.context);
    if *provider_type == AIProviderType::Custom {
        return limits.context.filter(|_| {
            limits.context_chosen
                || limits.context == limits.server_context
                || limits.context != table
        });
    }
    if limits.server_read {
        return limits.context;
    }
    table.into_iter().chain(limits.context).min()
}

/// Leaves room for the prompt: a maximum that does not fit in the context
/// window beside it is refused. Our estimate alone never leaves less than a
/// short reply.
pub fn fit_max_tokens(max_tokens: u32, context_tokens: Option<u32>, prompt_chars: usize) -> u32 {
    let Some(context) = context_tokens else {
        return max_tokens;
    };
    // Three characters for a token: code and JSON take more tokens than prose.
    let prompt = u32::try_from(prompt_chars.div_ceil(3)).unwrap_or(u32::MAX);
    max_tokens.min(context.saturating_sub(prompt).max(MIN_REPLY))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cases() -> Value {
        serde_json::from_str(include_str!("../../src/shared/max-tokens-cases.json")).unwrap()
    }

    #[test]
    fn the_shared_cases_give_the_number_the_app_gives() {
        let cases = cases();
        let cases = cases["cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let provider = AIProviderType::deserialize(&case["provider"]).unwrap();
            let limits = SavedLimits {
                saved: positive(&case["saved"]),
                chosen: case["chosen"] == true,
                ceiling: positive(&case["ceiling"]),
                general: positive(&case["general"]),
                general_chosen: case["general_chosen"] == true,
                ..SavedLimits::default()
            };
            let got = resolve_max_tokens(
                &provider,
                case["base_url"].as_str().unwrap(),
                case["model"].as_str().unwrap(),
                &limits,
            );
            assert_eq!(Some(got), positive(&case["want"]), "{}", case["name"]);
        }
    }

    #[test]
    fn the_shared_cases_leave_the_same_room_for_the_prompt() {
        let cases = cases();
        let cases = cases["fit"].as_array().unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let got = fit_max_tokens(
                positive(&case["max"]).unwrap(),
                positive(&case["context"]),
                case["chars"].as_u64().unwrap() as usize,
            );
            assert_eq!(Some(got), positive(&case["want"]), "{}", case["name"]);
        }
    }

    #[test]
    fn the_saved_model_is_the_one_of_this_endpoint() {
        let settings = json!({
            "providers": [
                {"id": "proxy", "type": "anthropic", "isEnabled": true, "baseUrl": "https://proxy.example/v1"},
                {"id": "off", "type": "anthropic", "isEnabled": false, "baseUrl": "https://api.anthropic.com/v1"},
                {"id": "path", "type": "anthropic", "isEnabled": true, "baseUrl": "https://api.anthropic.com/team/v1"},
                {"id": "own", "type": "anthropic", "isEnabled": true, "baseUrl": "https://API.anthropic.com/v1/"},
                {"id": "own-too", "type": "anthropic", "isEnabled": true, "baseUrl": "https://api.anthropic.com/v1"},
            ],
            "models": [
                {"providerId": "proxy", "name": "claude-opus-5-5", "maxTokens": 1000},
                {"providerId": "off", "name": "claude-opus-5-5", "maxTokens": 2000},
                {"providerId": "path", "name": "claude-opus-5-5", "maxTokens": 3000},
                {"providerId": "own", "name": "claude-opus-5-5", "maxTokens": 16000, "maxTokensChosen": true,
                 "maxContextTokens": 200000, "maxContextTokensChosen": true,
                 "providerCapabilities": {"maxTokens": 64000, "maxContextTokens": 300000}},
                {"providerId": "own-too", "name": "claude-opus-5-5", "maxTokens": 5000},
            ],
            "advancedSettings": {"maxTokens": 8192, "maxTokensChosen": true},
        });
        let read = |base_url: &str, model: &str| {
            let anthropic = AIProviderType::Anthropic;
            SavedLimits::from_settings(&settings, None, &anthropic, base_url, model)
        };
        // The provider in use is known: another at the same address is not it.
        let of = |id: &str| {
            let (anthropic, url) = (AIProviderType::Anthropic, "https://api.anthropic.com/v1");
            SavedLimits::from_settings(&settings, Some(id), &anthropic, url, "claude-opus-5-5")
        };
        assert_eq!(of("own").saved, Some(16000));
        assert_eq!(of("own-too").saved, Some(5000));
        assert!(!of("own-too").chosen);
        assert_eq!(of("gone").saved, None);
        assert_eq!(
            read("https://api.anthropic.com/v1", "claude-opus-5-5"),
            SavedLimits {
                saved: Some(16000),
                chosen: true,
                ceiling: Some(64000),
                general: Some(8192),
                general_chosen: true,
                context: Some(200000),
                context_chosen: true,
                server_context: Some(300000),
                server_read: true,
            }
        );
        // The local server is one, however its address was written in the app.
        for saved in ["", "http://127.0.0.1:11434/"] {
            let settings = json!({
                "providers": [{"id": "o", "type": "ollama", "isEnabled": true, "baseUrl": saved}],
                "models": [{"providerId": "o", "name": "m", "maxTokens": 9000}],
            });
            let (ollama, url) = (AIProviderType::Ollama, "http://localhost:11434");
            let limits = SavedLimits::from_settings(&settings, None, &ollama, url, "m");
            assert_eq!(limits.saved, Some(9000), "{saved}");
        }
        // Another model, or no settings at all, leaves the next in the order.
        assert_eq!(
            read("https://api.anthropic.com/v1", "claude-sonnet-5-5"),
            SavedLimits {
                general: Some(8192),
                general_chosen: true,
                ..SavedLimits::default()
            }
        );
        assert_eq!(
            SavedLimits::from_settings(&Value::Null, None, &AIProviderType::OpenAI, "", "m"),
            SavedLimits::default()
        );
    }

    #[test]
    fn the_shared_cases_give_the_window_the_app_gives() {
        let cases = cases();
        let cases = cases["window"].as_array().unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let provider = AIProviderType::deserialize(&case["provider"]).unwrap();
            let limits = SavedLimits {
                context: positive(&case["context"]),
                context_chosen: case["chosen"] == true,
                server_context: positive(&case["server"]),
                server_read: case["read"] == true,
                ..SavedLimits::default()
            };
            let got = context_tokens(&provider, case["model"].as_str().unwrap(), &limits);
            assert_eq!(got, positive(&case["want"]), "{}", case["name"]);
        }
    }

    #[test]
    fn a_window_past_the_catalog_is_cut_to_it_on_a_named_provider() {
        let saved = SavedLimits {
            context: Some(1_000_000),
            ..SavedLimits::default()
        };
        assert_eq!(
            context_tokens(&AIProviderType::OpenAI, "gpt-4-turbo", &saved),
            Some(128_000)
        );
    }
}
