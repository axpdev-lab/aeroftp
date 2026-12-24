// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! How many tokens a reply of the CLI agent may use.
//!
//! The app answers the same question in
//! `src/components/DevTools/aiChatMaxTokens.ts`: both run
//! `src/shared/max-tokens-cases.json`, so a rule changed on one side only turns
//! the other side's test red.

use crate::ai::AIProviderType;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

/// What the settings write until the user sets something else, both in the
/// general field and on a model whose limit nobody knows, and what the CLI agent
/// asks for when nothing else says.
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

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
    /// The output ceiling the provider gave for this model.
    pub ceiling: Option<u32>,
    /// Max Response Length of the general settings.
    pub general: Option<u32>,
    /// The context window saved on the model.
    pub context: Option<u32>,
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
    /// belong to a provider of the same type on the same host: the same name
    /// behind another endpoint can have other limits.
    pub fn from_settings(
        settings: &Value,
        provider_type: &AIProviderType,
        base_url: &str,
        model: &str,
    ) -> Self {
        let here = host(base_url);
        let same_endpoint = |id: &Value| {
            settings["providers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|provider| provider["id"] == *id)
                .any(|provider| {
                    AIProviderType::deserialize(&provider["type"])
                        .is_ok_and(|saved_type| saved_type == *provider_type)
                        && host(provider["baseUrl"].as_str().unwrap_or("")) == here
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
            ceiling: positive(&entry["providerCapabilities"]["maxTokens"]),
            general: positive(&settings["advancedSettings"]["maxTokens"]),
            context: positive(&entry["maxContextTokens"]),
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
    let known = table.into_iter().chain(limits.ceiling).min();
    let under_known = |value: u32| known.map_or(value, |known| value.min(known));
    if let Some(saved) = limits.saved {
        let filled_in = Some(saved) == table
            || Some(saved) == limits.ceiling
            || (table.is_none() && saved == DEFAULT_MAX_TOKENS);
        if !filled_in {
            return under_known(saved);
        }
    }
    let general = limits.general.unwrap_or(DEFAULT_MAX_TOKENS);
    match known {
        Some(known)
            if general == DEFAULT_MAX_TOKENS && counts_written_tokens(provider_type, base_url) =>
        {
            known
        }
        _ => under_known(general),
    }
}

/// The context window of a model: the smaller of the saved one and the
/// catalog's, or `None` when neither says.
pub fn context_tokens(model: &str, limits: &SavedLimits) -> Option<u32> {
    MODEL_LIMITS
        .get(model)
        .map(|known| known.context)
        .into_iter()
        .chain(limits.context)
        .min()
}

/// Leaves room for the prompt: a maximum that does not fit in the context
/// window beside it is refused. Never below what was always asked for.
pub fn fit_max_tokens(max_tokens: u32, context_tokens: Option<u32>, prompt_chars: usize) -> u32 {
    let Some(context) = context_tokens else {
        return max_tokens;
    };
    // Three characters for a token: code and JSON take more tokens than prose.
    let prompt = u32::try_from(prompt_chars.div_ceil(3)).unwrap_or(u32::MAX);
    max_tokens.min(context.saturating_sub(prompt).max(DEFAULT_MAX_TOKENS))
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
                ceiling: positive(&case["ceiling"]),
                general: positive(&case["general"]),
                context: None,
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
                {"id": "proxy", "type": "anthropic", "baseUrl": "https://proxy.example/v1"},
                {"id": "own", "type": "anthropic", "baseUrl": "https://api.anthropic.com/v1/"},
            ],
            "models": [
                {"providerId": "proxy", "name": "claude-opus-5-5", "maxTokens": 1000},
                {"providerId": "own", "name": "claude-opus-5-5", "maxTokens": 16000,
                 "maxContextTokens": 200000, "providerCapabilities": {"maxTokens": 64000}},
            ],
            "advancedSettings": {"maxTokens": 8192},
        });
        let read = |base_url: &str, model: &str| {
            SavedLimits::from_settings(&settings, &AIProviderType::Anthropic, base_url, model)
        };
        assert_eq!(
            read("https://api.anthropic.com/v1", "claude-opus-5-5"),
            SavedLimits {
                saved: Some(16000),
                ceiling: Some(64000),
                general: Some(8192),
                context: Some(200000),
            }
        );
        // Another model, or no settings at all, leaves the next in the order.
        assert_eq!(
            read("https://api.anthropic.com/v1", "claude-sonnet-5-5"),
            SavedLimits {
                general: Some(8192),
                ..SavedLimits::default()
            }
        );
        assert_eq!(
            SavedLimits::from_settings(&Value::Null, &AIProviderType::OpenAI, "", "m"),
            SavedLimits::default()
        );
    }
}
