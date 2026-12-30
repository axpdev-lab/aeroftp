// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Optional capability metadata from provider model discovery. Availability alone
//! never grants tool/vision support. Only the OpenRouter schema is read, which
//! Neon AI Gateway documents for its list too.
use crate::ai::{AIError, AIProviderType};
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelInfo {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    supports_tools: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supports_vision: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supports_thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supports_parallel_tools: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_context_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

fn positive(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
}

fn parse_model(value: &Value) -> Option<ModelInfo> {
    let id = value["id"].as_str()?.to_owned();
    if id.is_empty() {
        return None;
    }
    let parameters = value["supported_parameters"].as_array();
    let has = |name: &str| parameters.map(|p| p.iter().any(|v| v.as_str() == Some(name)));
    Some(ModelInfo {
        id,
        supports_tools: has("tools"),
        supports_vision: value["architecture"]["input_modalities"]
            .as_array()
            .map(|a| a.iter().any(|v| v.as_str() == Some("image"))),
        supports_thinking: parameters.map(|p| {
            p.iter()
                .any(|v| matches!(v.as_str(), Some("reasoning" | "reasoning_effort")))
        }),
        supports_parallel_tools: has("parallel_tool_calls"),
        max_context_tokens: positive(&value["context_length"]),
        max_tokens: positive(&value["top_provider"]["max_completion_tokens"]),
    })
}

/// Words that name what a model makes or does instead of chatting. Only for
/// providers whose list is bare ids; they are kinds of model, not model names.
const OTHER_KINDS: &[&str] = &[
    "audio",
    "dall",
    "embed",
    "embedding",
    "embeddings",
    "guard",
    "image",
    "images",
    "imagine",
    "live",
    "moderation",
    "ocr",
    "realtime",
    "rerank",
    "reranker",
    "safeguard",
    "sora",
    "speech",
    "transcribe",
    "transcription",
    "tts",
    "video",
    "voice",
    "whisper",
];

/// True when the provider's own entry, or failing that the model's name, says it
/// cannot run AeroAgent, which needs text answers and tool calls. No evidence
/// means it stays listed. The models of Ollama all stay: the user installed them
/// one by one, and one without tools can still chat.
pub(crate) fn unfit_for_agent(provider: &AIProviderType, model: &Value) -> bool {
    if *provider == AIProviderType::Ollama {
        return false;
    }
    let has = |list: &Value, name: &str| {
        list.as_array()
            .map(|l| l.iter().any(|v| v.as_str() == Some(name)))
    };
    let no = |flag: &Value| flag.as_bool() == Some(false);
    let capabilities = &model["capabilities"];
    let declared = [
        // OpenRouter's schema, shared by Kilo and Neon.
        match provider {
            // Listed, but not open to this account.
            AIProviderType::Neon if no(&model["enabled"]) => Some(true),
            AIProviderType::OpenRouter | AIProviderType::Kilo | AIProviderType::Neon => {
                has(&model["supported_parameters"], "tools").map(|tools| !tools)
            }
            AIProviderType::Novita => {
                has(&model["features"], "function-calling").map(|tools| !tools)
            }
            AIProviderType::Google => {
                has(&model["supportedGenerationMethods"], "generateContent").map(|chat| !chat)
            }
            _ => None,
        },
        // Mistral.
        capabilities["completion_chat"]
            .as_bool()
            .map(|chat| !chat || no(&capabilities["function_calling"])),
        // Fireworks, which marks embedding models as chat too.
        model["supports_chat"].as_bool().map(|chat| {
            !chat || no(&model["supports_tools"]) || model["kind"] == "EMBEDDING_MODEL"
        }),
        // Together.
        model["type"].as_str().and_then(|kind| match kind {
            "chat" => Some(false),
            "image" | "embedding" | "moderation" | "rerank" | "audio" | "video" | "transcribe" => {
                Some(true)
            }
            _ => None,
        }),
    ];
    if declared.contains(&Some(true)) {
        return true;
    }
    // Google lists its image and speech models as able to chat: names decide.
    if *provider != AIProviderType::Google && declared.contains(&Some(false)) {
        return false;
    }
    model["id"].as_str().is_some_and(|id| {
        id.to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|word| OTHER_KINDS.contains(&word))
    })
}

fn catalog_entry(provider: &AIProviderType, entry: &Value) -> Option<Value> {
    let mut info = if matches!(provider, AIProviderType::OpenRouter | AIProviderType::Neon) {
        serde_json::to_value(parse_model(entry)?).ok()?
    } else {
        serde_json::json!({"id": entry["id"].as_str().filter(|id| !id.is_empty())?})
    };
    // Ollama names what each installed model can do; older servers do not.
    if let (AIProviderType::Ollama, Some(can)) = (provider, entry["capabilities"].as_array()) {
        for (name, flag) in [
            ("tools", "supportsTools"),
            ("vision", "supportsVision"),
            ("thinking", "supportsThinking"),
        ] {
            info[flag] = can.iter().any(|c| c == name).into();
        }
    }
    if unfit_for_agent(provider, entry) {
        info["unfit"] = true.into();
    }
    Some(info)
}

fn public_catalog_entries(mut body: Value) -> Result<Vec<Value>, AIError> {
    match body.get_mut("data").map(Value::take) {
        Some(Value::Array(entries)) => Ok(entries),
        _ => Err(AIError::InvalidResponse(
            "Missing model catalog data".into(),
        )),
    }
}

pub(crate) async fn list(
    provider: AIProviderType,
    base_url: String,
    api_key: Option<String>,
) -> Result<Value, AIError> {
    let entries = if provider == AIProviderType::OpenRouter
        && base_url.trim_end_matches('/') == "https://openrouter.ai/api/v1"
    {
        // This catalog is public. Do not attach the user's credential to a public metadata request.
        let response = crate::ai::AI_HTTP_CLIENT
            .get("https://openrouter.ai/api/v1/models")
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(AIError::Api(format!(
                "Model catalog HTTP {}",
                response.status()
            )));
        }
        let catalog =
            crate::ai::read_response_json_bounded(response, crate::ai::MAX_JSON_BODY_BYTES).await?;
        public_catalog_entries(catalog)?
    } else {
        crate::ai::list_model_entries(&provider, &base_url, api_key).await?
    };
    Ok(entries
        .iter()
        .filter_map(|entry| catalog_entry(&provider, entry))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_distinguishes_declared_capabilities_from_absent_metadata() {
        let known = parse_model(&serde_json::json!({"id":"vendor/model:free","supported_parameters":["tools","reasoning"],"architecture":{"input_modalities":["text"]},"context_length":1000000,"top_provider":{"max_completion_tokens":32768}})).unwrap();
        assert_eq!(known.supports_tools, Some(true));
        assert_eq!(known.supports_vision, Some(false));
        assert_eq!(known.supports_thinking, Some(true));
        assert_eq!(known.supports_parallel_tools, Some(false));
        assert_eq!(known.max_context_tokens, Some(1000000));
        let absent = parse_model(&serde_json::json!({"id":"unknown","context_length":-1})).unwrap();
        assert_eq!(absent.supports_tools, None);
        assert_eq!(absent.supports_vision, None);
        assert_eq!(absent.max_context_tokens, None);
        assert!(parse_model(&serde_json::json!({"id":""})).is_none());
    }

    #[test]
    fn each_provider_schema_marks_the_models_that_cannot_run_the_agent() {
        use AIProviderType::*;
        let unfit = |p: AIProviderType, m: serde_json::Value| unfit_for_agent(&p, &m);
        use serde_json::json;
        for p in [OpenRouter, Kilo, Neon] {
            assert!(!unfit(
                p.clone(),
                json!({"id":"v/image-reader","supported_parameters":["tools"]})
            ));
            assert!(unfit(p, json!({"id":"v/m","supported_parameters":[]})));
        }
        // Neon says which models the account can use.
        for (enabled, want) in [
            (json!(false), true),
            (json!(true), false),
            (json!(null), false),
        ] {
            let entry = json!({"id":"m","supported_parameters":["tools"],"enabled":enabled});
            assert_eq!(unfit(Neon, entry), want, "{enabled}");
        }
        // What the user installed in Ollama is never hidden.
        for id in ["whisper-9", "x-embedding", "m-guard:7b"] {
            assert!(!unfit(
                Ollama,
                json!({"id":id,"capabilities":["completion"]})
            ));
        }
        let mistral = |chat: bool, tools: bool| json!({"id":"m","capabilities":{"completion_chat":chat,"function_calling":tools}});
        assert!(!unfit(Mistral, mistral(true, true)));
        assert!(unfit(Mistral, mistral(true, false)));
        assert!(unfit(Mistral, mistral(false, false)));
        assert!(!unfit(Together, json!({"id":"m","type":"chat"})));
        assert!(unfit(Together, json!({"id":"m","type":"rerank"})));
        assert!(!unfit(
            Fireworks,
            json!({"id":"m","supports_chat":true,"supports_tools":true,"kind":"HF_BASE_MODEL"})
        ));
        assert!(unfit(
            Fireworks,
            json!({"id":"m","supports_chat":true,"supports_tools":true,"kind":"EMBEDDING_MODEL"})
        ));
        assert!(!unfit(
            Novita,
            json!({"id":"m","features":["function-calling"]})
        ));
        assert!(unfit(
            Google,
            json!({"id":"m","supportedGenerationMethods":["embedContent"]})
        ));
        assert!(unfit(
            Google,
            json!({"id":"m-tts","supportedGenerationMethods":["generateContent"]})
        ));
        assert!(!unfit(
            Google,
            json!({"id":"m-pro","supportedGenerationMethods":["generateContent"]})
        ));
    }

    #[test]
    fn a_bare_list_is_judged_by_whole_words_only() {
        let unfit =
            |id: &str| unfit_for_agent(&AIProviderType::OpenAI, &serde_json::json!({"id": id}));
        for id in [
            "text-embedding-9-large",
            "x-tts-hd",
            "whisper-9",
            "x-realtime",
            "vendor/x-image-2",
        ] {
            assert!(unfit(id), "{id}");
        }
        // No evidence: listed. "olive" and "imagined" only contain a kind.
        for id in ["chat-9", "vendor/olive-70b", "imagined-7b", "x-vision"] {
            assert!(!unfit(id), "{id}");
        }
    }

    #[test]
    fn the_catalog_keeps_unfit_models_and_says_so() {
        let entry =
            |id: &str| catalog_entry(&AIProviderType::OpenAI, &serde_json::json!({"id": id}));
        assert_eq!(entry("chat-9"), Some(serde_json::json!({"id": "chat-9"})));
        assert_eq!(
            entry("x-tts"),
            Some(serde_json::json!({"id": "x-tts", "unfit": true}))
        );
        assert_eq!(entry(""), None);
    }

    #[test]
    fn ollama_says_which_installed_models_have_tools() {
        let entry = |fields: Value| {
            let mut entry = serde_json::json!({"id":"m:7b","name":"m:7b"});
            for (key, value) in fields.as_object().unwrap() {
                entry[key] = value.clone();
            }
            catalog_entry(&AIProviderType::Ollama, &entry).unwrap()
        };
        assert_eq!(
            entry(serde_json::json!({"capabilities":["completion","tools","thinking"]})),
            serde_json::json!({"id":"m:7b","supportsTools":true,"supportsVision":false,"supportsThinking":true})
        );
        assert_eq!(
            entry(serde_json::json!({"capabilities":["completion"]}))["supportsTools"],
            false
        );
        assert_eq!(
            entry(serde_json::json!({})),
            serde_json::json!({"id":"m:7b"})
        );
    }

    #[test]
    fn a_public_catalog_of_the_wrong_shape_is_an_error_not_a_panic() {
        use serde_json::json;
        for odd in [
            json!("ok"),
            json!(1),
            json!(true),
            json!(null),
            json!([]),
            json!({"data": 1}),
        ] {
            assert!(public_catalog_entries(odd.clone()).is_err(), "{odd}");
        }
        let entries = public_catalog_entries(json!({"data": [{"id": "a"}]})).unwrap();
        assert_eq!(entries, [json!({"id": "a"})]);
    }
}
