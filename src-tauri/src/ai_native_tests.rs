// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use super::*;

fn request(provider: &str, model: &str) -> AIRequest {
    serde_json::from_value(json!({
        "provider_type":provider,"model":model,"base_url":"https://api.example.test/v1",
        "turn_scope":"foreground-1","messages":[{"role":"user","content":"inspect"}],
        "max_tokens":4096,"temperature":0.3,"top_p":0.4,"top_k":20,"thinking_budget":0,
        "tools":[{"name":"inspect","description":"Inspect","parameters":{"type":"object"}}]
    }))
    .unwrap()
}

fn assistant(request: &AIRequest, payload: Value) -> crate::ai::ChatMessage {
    let mut message: crate::ai::ChatMessage =
        serde_json::from_value(json!({"role":"assistant","content":""})).unwrap();
    message.native_turn = capture(request, payload);
    message
}

fn result(id: &str, content: &str) -> crate::ai::ChatMessage {
    serde_json::from_value(json!({"role":"tool","content":content,"tool_call_id":id})).unwrap()
}

#[test]
fn model_studio_contract_is_endpoint_scoped_and_preserves_reasoning() {
    for provider in ["custom", "qwen"] {
        for model in [
            "qwen3.8-flash",
            "qwen3.8-max-0902",
            "qwen3.8-2.4t-a95b",
            "deepseek-v4-pro-0813",
            "deepseek-v4.1-flash",
            "kimi-k3",
        ] {
            let mut req = request(provider, model);
            req.base_url =
                "https://llm-test.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1".into();
            assert!(modern_chat(&req));
            let payload = json!({"role":"assistant","content":null,"reasoning_content":"opaque","tool_calls":[{"id":"read-1","type":"function","function":{"name":"inspect","arguments":"{}"}}]});
            req.messages.push(assistant(&req, payload.clone()));
            req.messages.push(result("read-1", "missing file"));
            for stream in [false, true] {
                let body = chat_body(&req, stream).unwrap();
                assert_eq!(body["messages"][1], payload);
                assert_eq!(body["max_tokens"], 4096);
                assert!(body.get("thinking_budget").is_none());
            }
            req.thinking_budget = Some(20000);
            assert_eq!(
                effort(&req).unwrap().unwrap(),
                if model.starts_with("qwen") {
                    "xhigh"
                } else {
                    "high"
                }
            );
            req.web_search = Some(true);
            let body = chat_body(&req, false).unwrap();
            if model == "kimi-k3" {
                // Hosted search is not part of the Kimi contract: run without it.
                assert!(body.get("enable_search").is_none());
            } else {
                assert_eq!(body["enable_search"], true);
            }
        }
    }
    let mut req = request("custom", "kimi-k3");
    for url in [
        "https://dashscope-intl.aliyuncs.com.evil.test/compatible-mode/v1",
        "http://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        "https://user@dashscope-intl.aliyuncs.com/compatible-mode/v1",
        "https://dashscope-intl.aliyuncs.com/compatible-mode/v1?route=other",
        "https://dashscope-intl.aliyuncs.com:8443/compatible-mode/v1",
        "https://llm-test.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
        "https://nested.llm-test.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
    ] {
        req.base_url = url.into();
        assert!(!modern_chat(&req), "{url}");
    }
    req.base_url = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/".into();
    assert!(modern_chat(&req));
    req.model = "unknown".into();
    assert!(!modern_chat(&req));
}

#[test]
fn gateway_continuations_keep_reasoning_and_provider_identity() {
    for (provider, model) in [
        ("nvidia", "moonshotai/kimi-k3"),
        ("nvidia", "z-ai/glm-5.3"),
        ("openrouter", "qwen/qwen3.8-27b:free"),
    ] {
        let mut req = request(provider, model);
        assert!(modern_chat(&req));
        let payload = json!({"role":"assistant","content":null,"reasoning_content":"opaque","reasoning_details":[{"type":"reasoning.encrypted","data":"private"}],"tool_calls":[{"id":"read-1","type":"function","function":{"name":"inspect","arguments":"{}"}}]});
        req.messages.push(assistant(&req, payload.clone()));
        req.messages.push(result("read-1", "missing file"));
        for stream in [false, true] {
            let body = chat_body(&req, stream).unwrap();
            assert_eq!(body["messages"][1], payload);
            assert_eq!(body["messages"][2]["tool_call_id"], "read-1");
            assert_eq!(body["max_tokens"], 4096);
            assert!(body.get("max_completion_tokens").is_none());
            if provider == "nvidia" {
                assert_eq!(body["reasoning_effort"], "low");
            }
        }
        req.provider_type = crate::ai::AIProviderType::Custom;
        assert!(validate_history(&req).is_err());
    }
}

#[test]
fn modern_efforts_and_sampling_are_model_aware() {
    for (provider, model, expected) in [
        ("kimi", "kimi-k3", "low"),
        ("xai", "grok-4.7", "low"),
        ("openai", "gpt-6-sol", "none"),
    ] {
        let mut req = request(provider, model);
        for stream in [false, true] {
            let body = chat_body(&req, stream).unwrap();
            assert_eq!(body["reasoning_effort"], expected);
            for field in ["temperature", "top_p", "top_k", "thinking_budget"] {
                assert!(body.get(field).is_none());
            }
        }
        req.reasoning_effort = Some("ultra".into());
        assert!(chat_body(&req, false).is_err());
    }
    let mut kimi = request("kimi", "kimi-k3");
    kimi.thinking_budget = Some(6000);
    assert_eq!(chat_body(&kimi, false).unwrap()["reasoning_effort"], "high");
    kimi.thinking_budget = Some(100000);
    assert_eq!(chat_body(&kimi, false).unwrap()["reasoning_effort"], "max");
    assert_eq!(
        chat_body(&kimi, false).unwrap()["max_completion_tokens"],
        4096
    );
    let mut grok = request("xai", "grok-4.7");
    grok.thinking_budget = Some(100000);
    assert_eq!(chat_body(&grok, true).unwrap()["reasoning_effort"], "xhigh");
}

#[test]
fn gpt6_tool_transport_never_silently_falls_back() {
    let astra = request("openai", "gpt-6-astra");
    assert!(chat_body(&astra, false).is_err());
    let mut sol = request("openai", "gpt-6-sol");
    sol.thinking_budget = Some(20000);
    assert!(chat_body(&sol, true).is_err());
    sol.use_responses_api = Some(true);
    assert_eq!(
        crate::openai_responses::build_request_body(&sol, true).unwrap()["reasoning"]["effort"],
        "medium"
    );
    let mut astra = astra;
    astra.use_responses_api = Some(true);
    assert_eq!(
        crate::openai_responses::build_request_body(&astra, false).unwrap()["reasoning"]["effort"],
        "low"
    );
}

#[test]
fn anthropic_always_on_adaptive_and_no_sampling_on_both_paths() {
    for model in ANTHROPIC_NATIVE_MODELS.iter().copied() {
        let req = request("anthropic", model);
        for stream in [false, true] {
            let body = anthropic_body(&req, stream).unwrap();
            assert_eq!(body["thinking"]["type"], "adaptive");
            assert_eq!(body["output_config"]["effort"], "low");
            for key in ["temperature", "top_p", "top_k", "tool_choice"] {
                assert!(body.get(key).is_none());
            }
        }
    }
}

#[test]
fn two_kimi_tool_round_trips_preserve_complete_assistant_and_errors() {
    let mut req = request("kimi", "kimi-k3");
    for id in ["call-1", "call-2"] {
        let payload = json!({"role":"assistant","content":null,"reasoning_content":"opaque thinking","vendor_extension":{"token":"keep"},"tool_calls":[{"id":id,"type":"function","function":{"name":"inspect","arguments":"{}"}}]});
        let parsed = parse(
            &req,
            &json!({"choices":[{"message":payload,"finish_reason":"tool_calls"}]}),
        )
        .unwrap();
        let mut message = assistant(&req, payload.clone());
        message.native_turn = parsed.native_turn;
        req.messages.push(message);
        assert!(chat_body(&req, false).is_err()); // Missing tool result.
        req.messages
            .push(result(id, "Error: file absent; choose another path"));
        let body = chat_body(&req, false).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[messages.len() - 2], payload);
        assert_eq!(messages.last().unwrap()["tool_call_id"], id);
    }
    assert_eq!(
        chat_body(&req, true).unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
}

#[test]
fn anthropic_parallel_results_follow_unchanged_thinking_and_tool_blocks() {
    let mut req = request("anthropic", "claude-opus-5-5");
    for n in [1, 2] {
        let a = format!("a{n}");
        let b = format!("b{n}");
        let payload = json!([
            {"type":"thinking","thinking":"","signature":"opaque-signed"},
            {"type":"redacted_thinking","data":"opaque-redacted"},
            {"type":"tool_use","id":a,"name":"inspect","input":{}},
            {"type":"tool_use","id":b,"name":"inspect","input":{}}
        ]);
        req.messages.push(assistant(&req, payload.clone()));
        req.messages.push(result(&a, "ok"));
        assert!(anthropic_body(&req, false).is_err());
        req.messages.push(result(&b, "Error: not found"));
        let body = anthropic_body(&req, true).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[messages.len() - 2]["content"], payload);
        assert_eq!(
            messages.last().unwrap()["content"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
}

/// Claude ties its thinking to the tools it was produced with and refuses it
/// under another list, and `tool_search` adds tools in the middle of a turn.
/// The request asks for that thinking to be left out instead of refused.
#[tokio::test]
async fn anthropic_thinking_sent_back_does_not_block_a_turn_that_loads_tools() {
    let mut req = request("anthropic", "claude-opus-5-6");
    req.api_key = Some("fixture".into());
    let client = reqwest::Client::new();
    let beta = |req: &AIRequest, body: &Value| {
        let sent = post(&client, req, body).unwrap().build().unwrap();
        sent.headers()
            .get("anthropic-beta")
            .map(|value| value.to_str().unwrap().to_owned())
    };

    // Nothing to check in a request that sends no thinking back.
    let body = anthropic_body(&req, true).unwrap();
    assert!(body["thinking"].get("block_binding").is_none());
    assert_eq!(beta(&req, &body), None);

    for kind in ["thinking", "redacted_thinking"] {
        let mut req = req.clone();
        let payload = json!([
            {"type":kind,"thinking":"","signature":"signed","data":"opaque"},
            {"type":"tool_use","id":"a","name":"inspect","input":{}}
        ]);
        req.messages.push(assistant(&req, payload.clone()));
        req.messages.push(result("a", "loaded"));
        for stream in [false, true] {
            let body = anthropic_body(&req, stream).unwrap();
            assert_eq!(body["messages"][1]["content"], payload);
            assert_eq!(
                body["thinking"]["block_binding"]["prefix_mismatch_behavior"],
                "drop_block"
            );
            // The setting without its header is refused.
            assert_eq!(
                beta(&req, &body).as_deref(),
                Some("thinking-binding-controls-2026-08-01")
            );
        }
        // A model that does not tie its thinking gets the request it got before.
        let mut older = request("anthropic", "claude-opus-5");
        older.api_key = Some("fixture".into());
        older.messages.push(assistant(&older, payload.clone()));
        older.messages.push(result("a", "loaded"));
        let body = anthropic_body(&older, true).unwrap();
        assert_eq!(body["messages"][1]["content"], payload);
        assert!(body["thinking"].get("block_binding").is_none());
        assert_eq!(beta(&older, &body), None);
    }
}

#[test]
fn responses_replay_two_turns_including_encrypted_reasoning_and_phase() {
    let mut req = request("openai", "gpt-6-astra");
    req.use_responses_api = Some(true);
    // Under store:false a reasoning item is replayable only with its encrypted
    // content, which the provider returns only when the request asks for it.
    let first = crate::openai_responses::build_request_body(&req, true).unwrap();
    assert_eq!(first["include"], json!(["reasoning.encrypted_content"]));
    for id in ["first", "second"] {
        let output = json!([
            {"type":"reasoning","id":"rs1","encrypted_content":"opaque","summary":[]},
            {"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"checking"}]},
            {"type":"function_call","call_id":id,"name":"inspect","arguments":"{}"}
        ]);
        req.messages.push(assistant(&req, output.clone()));
        req.messages.push(result(id, "ok"));
        let body = crate::openai_responses::build_request_body(&req, false).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(
            &input[input.len() - 4..input.len() - 1],
            output.as_array().unwrap()
        );
        assert_eq!(input.last().unwrap()["call_id"], id);
        assert_eq!(body["store"], false);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }
}

#[test]
fn reject_scope_model_endpoint_transport_changes_and_orphan_results() {
    let mut req = request("kimi", "kimi-k3");
    req.messages.push(assistant(
        &req,
        json!({"role":"assistant","content":"hello"}),
    ));
    for field in ["scope", "model", "endpoint", "provider", "transport"] {
        let mut changed = req.clone();
        match field {
            "scope" => changed.turn_scope = Some("branch-2".into()),
            "model" => changed.model = "other".into(),
            "endpoint" => changed.base_url = "https://other.test/v1".into(),
            "provider" => changed.provider_type = AIProviderType::Custom,
            _ => {
                changed.provider_type = AIProviderType::OpenAI;
                changed.use_responses_api = Some(true);
            }
        }
        assert!(validate_history(&changed).is_err(), "{field}");
    }
    req.messages.push(result("orphan", "bad"));
    assert!(validate_history(&req).is_err());
}

#[test]
fn openrouter_stream_replays_reasoning_detail_chunks_verbatim() {
    let mut req = request("openrouter", "anthropic/claude-fable-5.1");
    let mut state = StreamState::default();
    let details = vec![
        json!({"index":0,"id":"reasoning-text-1","type":"reasoning.text","format":"anthropic-claude-v1","text":"first","signature":null}),
        json!({"index":0,"id":"reasoning-text-1","type":"reasoning.text","format":"anthropic-claude-v1","text":"second","signature":"signed"}),
        json!({"id":null,"type":"reasoning.encrypted","format":"unknown","data":"opaque"}),
    ];
    for detail in &details {
        state.ingest(&json!({"choices":[{"delta":{"role":"assistant","reasoning_details":[detail]},"finish_reason":null}]}), false).unwrap();
    }
    state.ingest(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"inspect","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}), false).unwrap();
    state.complete = true;
    let response = state.finish(&req).unwrap();
    let turn = response.native_turn.unwrap();
    assert_eq!(turn.payload["reasoning_details"], json!(details));
    let mut message: crate::ai::ChatMessage =
        serde_json::from_value(json!({"role":"assistant","content":""})).unwrap();
    message.native_turn = Some(turn);
    req.messages.push(message);
    req.messages.push(result("c1", "missing file"));
    for stream in [false, true] {
        assert_eq!(
            chat_body(&req, stream).unwrap()["messages"][1]["reasoning_details"],
            json!(details)
        );
    }
    let mut invalid = StreamState::default();
    assert!(invalid
        .ingest(
            &json!({"choices":[{"delta":{"reasoning_details":["invalid"]}}]}),
            false
        )
        .is_err());
}

#[test]
fn kimi_stream_retains_reasoning_unknown_fields_and_split_tool_arguments() {
    let req = request("kimi", "kimi-k3");
    let mut state = StreamState::default();
    for delta in [
        json!({"role":"assistant","reasoning_content":"reason","vendor_state":"opaque"}),
        json!({"reasoning_content":"ing","tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"inspect","arguments":"{\"path\":"}}]}),
        json!({"tool_calls":[{"index":0,"function":{"arguments":"\"file\"}"}}]}),
    ] {
        state
            .ingest(
                &json!({"choices":[{"delta":delta,"finish_reason":null}]}),
                false,
            )
            .unwrap();
    }
    assert!(state.finish(&req).is_err()); // Drop before terminal marker.
    state
        .ingest(
            &json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            false,
        )
        .unwrap();
    assert!(state.finish(&req).is_err()); // Still missing [DONE].
    state.complete = true;
    let parsed = state.finish(&req).unwrap();
    let native = parsed.native_turn.unwrap();
    assert_eq!(native.payload["reasoning_content"], "reasoning");
    assert_eq!(native.payload["vendor_state"], "opaque");
    assert_eq!(
        parsed.tool_calls.unwrap()[0].arguments,
        json!({"path":"file"})
    );
}

#[test]
fn anthropic_stream_retains_signature_redacted_block_and_tool_input() {
    let req = request("anthropic", "claude-opus-5-5");
    let mut state = StreamState::default();
    let events = vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"hidden"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"c","name":"inspect","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"f\"}"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ];
    for event in events {
        state.ingest(&event, true).unwrap();
    }
    let parsed = state.finish(&req).unwrap();
    let native = parsed.native_turn.unwrap();
    assert_eq!(native.payload[0]["signature"], "signed");
    assert_eq!(native.payload[1]["data"], "hidden");
    assert_eq!(native.payload[2]["input"], json!({"path":"f"}));
}

#[test]
fn anthropic_stream_accepts_a_tool_call_without_arguments() {
    let req = request("anthropic", "claude-opus-5-5");
    let ingest = |partial: &str| {
        let mut state = StreamState::default();
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c","name":"server_list_saved","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":partial}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}),
            json!({"type":"message_stop"}),
        ] {
            state.ingest(&event, true)?;
        }
        Ok::<_, String>(state)
    };
    for empty in ["", " "] {
        let parsed = ingest(empty).unwrap().finish(&req).unwrap();
        assert_eq!(parsed.tool_calls.unwrap()[0].arguments, json!({}));
        assert_eq!(parsed.native_turn.unwrap().payload[0]["input"], json!({}));
    }
    // Arguments cut in the middle are still an error, never an empty call.
    assert!(ingest("{\"path\":").is_err());
}

/// A call cut by the token limit ended the turn with "Incomplete Anthropic
/// message", which says neither what happened nor what to do about it.
#[test]
fn a_tool_call_cut_by_the_token_limit_says_so() {
    let ends_with = |closed: bool, reason: &str| {
        let mut state = StreamState::default();
        let mut events = vec![
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c","name":"local_write","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"/a\",\"content\":\"xx"}}),
        ];
        if closed {
            events.push(json!({"type":"content_block_stop","index":0}));
        }
        events.push(json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":4096}}));
        for event in &events {
            state.ingest(event, true).expect("setup: the call arrives");
        }
        let error = state
            .ingest(&json!({"type":"message_stop"}), true)
            .unwrap_err();
        assert!(!state.complete, "a cut call was taken as whole");
        error
    };
    for closed in [true, false] {
        let error = ends_with(closed, "max_tokens");
        assert!(
            error.contains("token limit") && error.contains("local_write"),
            "closed={closed}: {error}"
        );
    }
    // Any other end is not blamed on the limit.
    assert_eq!(ends_with(true, "tool_use"), "Invalid streamed tool JSON");
    assert_eq!(ends_with(false, "tool_use"), "Incomplete Anthropic message");
}

#[test]
fn incomplete_responses_never_publish_executable_tools_or_native_state() {
    let req = request("kimi", "kimi-k3");
    let value = json!({"choices":[{"message":{"role":"assistant","content":"partial","tool_calls":[{"id":"c","function":{"name":"inspect","arguments":"{}"}}]},"finish_reason":"length"}]});
    let parsed = parse(&req, &value).unwrap();
    assert!(parsed.native_turn.is_none());
    assert!(parsed.tool_calls.is_none());
    assert!(parsed.content.contains("incomplete"));
    let mut state = StreamState::default();
    assert!(state
        .ingest(&json!({"type":"error","error":{"message":"failed"}}), true)
        .is_err());
    assert!(state.finish(&req).is_err());
}

#[test]
fn native_debug_does_not_reveal_opaque_content() {
    let req = request("kimi", "kimi-k3");
    let turn = capture(&req, json!({"secret":"do-not-log"})).unwrap();
    assert!(!format!("{turn:?}").contains("do-not-log"));
}

#[derive(Default)]
struct Sink(std::sync::Mutex<Vec<crate::ai_stream::StreamChunk>>);
impl crate::ai_core::EventSink for Sink {
    fn emit_stream_chunk(&self, _: &str, chunk: &crate::ai_stream::StreamChunk) {
        self.0.lock().unwrap().push(chunk.clone());
    }
    fn emit_tool_progress(&self, _: &crate::ai_core::ToolProgress) {}
    fn emit_app_control(&self, _: &str, _: &Value) {}
}

#[tokio::test]
async fn cancelled_native_stream_never_emits_success_or_tools() {
    let req = request("kimi", "kimi-k3");
    let sink = Sink::default();
    let cancel = std::sync::atomic::AtomicBool::new(true);
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        stream(&reqwest::Client::new(), &req, &sink, "cancelled", &cancel),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(sink.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn actual_sse_reader_publishes_native_tools_only_after_terminal_marker() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for complete in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut chunk = [0u8; 4096];
            let (header_end, length) = loop {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                received.extend_from_slice(&chunk[..n]);
                if let Some(index) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&received[..index]);
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap();
                    break (index + 4, length);
                }
            };
            while received.len() < header_end + length {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                received.extend_from_slice(&chunk[..n]);
            }
            let body: Value =
                serde_json::from_slice(&received[header_end..header_end + length]).unwrap();
            assert_eq!(body["stream"], true);
            assert!(body.get("temperature").is_none());
            let delta = json!({"choices":[{"delta":{"role":"assistant","reasoning_content":"opaque","tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"inspect","arguments":"{}"}}]},"finish_reason":null}]});
            let terminal = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":2,"completion_tokens":3}});
            let events = format!(
                "data: {delta}\n\ndata: {terminal}\n\n{}",
                if complete { "data: [DONE]\n\n" } else { "" }
            );
            let response=format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",events.len());
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let mut req = request("kimi", "kimi-k3");
        req.base_url = format!("http://{address}/v1");
        let sink = Sink::default();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream(&reqwest::Client::new(), &req, &sink, "fixture", &cancel),
        )
        .await
        .unwrap();
        server.await.unwrap();
        let chunks = sink.0.lock().unwrap();
        if complete {
            outcome.unwrap();
            let final_chunk = chunks.last().unwrap();
            assert!(final_chunk.done);
            assert_eq!(final_chunk.tool_calls.as_ref().unwrap()[0].id, "c");
            assert_eq!(
                final_chunk.native_turn.as_ref().unwrap().payload["reasoning_content"],
                "opaque"
            );
        } else {
            assert!(outcome.is_err());
            assert!(chunks.iter().all(|chunk| !chunk.done
                && chunk.tool_calls.is_none()
                && chunk.native_turn.is_none()));
        }
    }
}

#[test]
fn top_level_results_are_validated_like_message_results() {
    let mut req = request("kimi", "kimi-k3");
    req.messages.push(assistant(&req, json!({"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"inspect","arguments":"{}"}}]})));
    req.tool_results =
        Some(serde_json::from_value(json!([{"tool_call_id":"c1","content":"ok"}])).unwrap());
    assert!(chat_body(&req, false).is_ok());
    req.messages.push(result("c1", "duplicate"));
    assert!(chat_body(&req, false).is_err());
}

#[test]
fn invalid_tool_identity_or_arguments_cannot_be_executed() {
    let req = request("kimi", "kimi-k3");
    for (id, args) in [("", "{}"), ("c1", "[]"), ("c1", "null")] {
        let response = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{"id":id,"function":{"name":"inspect","arguments":args}}]}}]});
        assert!(parse(&req, &response).is_err());
    }
}

/// M10 of the 4.2.1 review: a tool without parameters may come back with
/// `arguments: ""` (or only whitespace) instead of `"{}"`, and the parse
/// refused the whole turn as "Invalid tool arguments JSON". Empty arguments
/// are the empty object; anything else still has to be a JSON object.
#[test]
fn a_zero_argument_tool_call_with_empty_arguments_is_an_empty_object() {
    let req = request("kimi", "kimi-k3");
    for args in ["", "   ", "\n"] {
        let response = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"inspect","arguments":args}}]}}]});
        let parsed =
            parse(&req, &response).unwrap_or_else(|e| panic!("arguments {args:?} refused: {e}"));
        let calls = parsed.tool_calls.expect("the call is kept");
        assert_eq!(calls[0].arguments, json!({}), "arguments {args:?}");
    }
}

/// Missing or non-string arguments are not the blank of a zero-argument
/// call: the parse read both as `""`, accepted them as the empty object, and
/// would execute a call the model never really made.
#[test]
fn missing_or_typed_tool_arguments_are_refused() {
    let req = request("kimi", "kimi-k3");
    for arguments in [json!(null), json!({"path": "f"}), json!(3)] {
        let response = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"inspect","arguments":arguments}}]}}]});
        assert!(
            parse(&req, &response).is_err(),
            "arguments {arguments} accepted"
        );
    }
    // No `arguments` field at all is refused the same way.
    let response = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"inspect"}}]}}]});
    assert!(parse(&req, &response).is_err());
}

#[test]
fn refusal_is_visible_without_exposing_reasoning() {
    let req = request("openai", "gpt-6-sol");
    let parsed = parse(&req, &json!({"choices":[{"message":{"role":"assistant","content":null,"refusal":"Cannot help with this","reasoning_content":"opaque"},"finish_reason":"stop"}]})).unwrap();
    assert_eq!(parsed.content, "Cannot help with this");
    assert!(parsed.tool_calls.is_none());
    let mut state = StreamState::default();
    let (text, thinking) = state
        .ingest(
            &json!({"choices":[{"delta":{"refusal":"Cannot help with this"}}]}),
            false,
        )
        .unwrap();
    assert_eq!(text, parsed.content);
    assert!(thinking.is_empty());
}

#[test]
fn historical_anthropic_tool_records_remain_paired_without_opaque_storage() {
    let mut req = request("anthropic", "claude-fable-5-1");
    req.messages.push(serde_json::from_value(json!({"role":"assistant","content":"Inspecting","tool_calls_echo":[{"id":"old","name":"inspect","arguments":"{}"}]})).unwrap());
    req.messages.push(result("old", "old result"));
    req.messages
        .push(serde_json::from_value(json!({"role":"user","content":"Next task"})).unwrap());
    let body = anthropic_body(&req, false).unwrap();
    assert_eq!(body["messages"][1]["content"][1]["type"], "tool_use");
    assert_eq!(body["messages"][1]["content"][1]["id"], "old");
    assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "old");
    assert!(!body.to_string().contains("signature"));
}

#[test]
fn responses_replay_drops_reasoning_without_encrypted_content() {
    // A model that reasons by default, with no effort requested (the CLI case).
    let mut req = request("openai", "gpt-6-sol");
    req.use_responses_api = Some(true);
    req.thinking_budget = None;
    let first = crate::openai_responses::build_request_body(&req, false).unwrap();
    assert_eq!(first["include"], json!(["reasoning.encrypted_content"]));
    let output = json!([
        {"type":"reasoning","id":"rs_plain","summary":[]},
        {"type":"reasoning","id":"rs_null","encrypted_content":null,"summary":[]},
        {"type":"reasoning","id":"rs_kept","encrypted_content":"opaque","summary":[]},
        {"type":"function_call","call_id":"c1","name":"inspect","arguments":"{}"}
    ]);
    req.messages.push(assistant(&req, output));
    req.messages.push(result("c1", "ok"));
    for stream in [false, true] {
        let body = crate::openai_responses::build_request_body(&req, stream).unwrap();
        let input = body["input"].as_array().unwrap();
        let reasoning: Vec<&Value> = input.iter().filter(|i| i["type"] == "reasoning").collect();
        assert_eq!(reasoning.len(), 1, "{input:?}");
        assert_eq!(reasoning[0]["id"], "rs_kept");
        assert_eq!(input[input.len() - 2]["call_id"], "c1");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }
    // A model with no reviewed reasoning contract is not asked for reasoning
    // content it may reject, unless it already produced reasoning to replay.
    let mut plain = request("openai", "gpt-4.1");
    plain.use_responses_api = Some(true);
    assert!(crate::openai_responses::build_request_body(&plain, false)
        .unwrap()
        .get("include")
        .is_none());
}

#[test]
fn chat_deltas_skip_null_identity_and_keep_repeated_ids_whole() {
    let req = request("nvidia", "z-ai/glm-5.3");
    let mut state = StreamState::default();
    for delta in [
        json!({"role":"assistant","content":"","tool_calls":[{"index":0,"id":"call-1","type":"function","function":{"name":"inspect","arguments":""}}]}),
        json!({"role":null,"content":null,"tool_calls":[{"index":0,"id":"call-1","type":null,"function":{"name":"inspect","arguments":"{\"path\":"}}]}),
        json!({"role":null,"tool_calls":[{"index":0,"id":"","type":"function","function":{"name":null,"arguments":"\"f\"}"}}]}),
    ] {
        state
            .ingest(
                &json!({"choices":[{"delta":delta,"finish_reason":null}]}),
                false,
            )
            .unwrap();
    }
    state
        .ingest(
            &json!({"choices":[{"delta":{"role":null},"finish_reason":"tool_calls"}]}),
            false,
        )
        .unwrap();
    state.complete = true;
    let parsed = state.finish(&req).unwrap();
    let call = &parsed.tool_calls.unwrap()[0];
    assert_eq!(
        (call.id.as_str(), call.name.as_str()),
        ("call-1", "inspect")
    );
    assert_eq!(call.arguments, json!({"path":"f"}));
    let native = parsed.native_turn.unwrap();
    assert_eq!(native.payload["role"], "assistant");
    assert_eq!(native.payload["tool_calls"][0]["id"], "call-1");

    // A different non-empty identity is still a conflict, never a merge.
    for conflicting in [
        json!({"role":"user"}),
        json!({"tool_calls":[{"index":0,"id":"call-2"}]}),
        json!({"tool_calls":[{"index":0,"function":{"name":"delete"}}]}),
    ] {
        let mut state = StreamState::default();
        state
            .ingest(&json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call-1","type":"function","function":{"name":"inspect","arguments":"{}"}}]}}]}), false)
            .unwrap();
        assert!(
            state
                .ingest(&json!({"choices":[{"delta":conflicting}]}), false)
                .is_err(),
            "{conflicting}"
        );
    }
}

#[test]
fn kimi_k3_runs_without_hosted_search_when_the_global_toggle_is_on() {
    let mut req = request("kimi", "kimi-k3");
    req.web_search = Some(true);
    for stream in [false, true] {
        let body = chat_body(&req, stream).unwrap();
        assert!(body.get("enable_search").is_none());
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    }
}

/// One HTTP exchange on 127.0.0.1. Resolves to the lowercased request head
/// and the JSON request body.
async fn one_shot_server(
    status: &'static str,
    content_type: &'static str,
    reply: String,
) -> (String, tokio::task::JoinHandle<(String, Value)>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut received = Vec::new();
        let mut chunk = [0u8; 4096];
        let (head, header_end, length) = loop {
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            received.extend_from_slice(&chunk[..n]);
            if let Some(index) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&received[..index]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse::<usize>().unwrap())
                    .unwrap_or(0);
                break (head, index + 4, length);
            }
        };
        while received.len() < header_end + length {
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            received.extend_from_slice(&chunk[..n]);
        }
        let request_body =
            serde_json::from_slice(&received[header_end..header_end + length]).unwrap_or_default();
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        (head, request_body)
    });
    (format!("http://{address}/v1"), server)
}

#[tokio::test]
async fn provider_errors_keep_status_and_a_bounded_body() {
    let client = reqwest::Client::new();
    let mut req = request("nvidia", "z-ai/glm-5.3");
    // call(): an HTML 404 is reported with its status and text, not as a JSON
    // decoding failure.
    let page = format!(
        "<html><body>No route for this model {}</body></html>",
        "x".repeat(4000)
    );
    let (base, server) = one_shot_server("404 Not Found", "text/html", page).await;
    req.base_url = base;
    let err = call(&client, &req).await.unwrap_err().to_string();
    server.await.unwrap();
    assert!(
        err.contains("404") && err.contains("No route for this model"),
        "{err}"
    );
    assert!(err.len() < 1000, "unbounded: {} bytes", err.len());

    // stream(): the body of a refused request survives too.
    let refusal = json!({"error":{"message":"Rate limit reached for this key"}}).to_string();
    let (base, server) =
        one_shot_server("429 Too Many Requests", "application/json", refusal).await;
    req.base_url = base;
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let err = stream(&client, &req, &Sink::default(), "refused", &cancel)
        .await
        .unwrap_err()
        .to_string();
    server.await.unwrap();
    assert!(
        err.contains("429") && err.contains("Rate limit reached for this key"),
        "{err}"
    );

    // An SSE error event keeps the provider's message, on both event shapes.
    let err = StreamState::default()
        .ingest(
            &json!({"error":{"message":"Upstream model overloaded"}}),
            false,
        )
        .unwrap_err();
    assert!(err.contains("Upstream model overloaded"), "{err}");
    let err = StreamState::default()
        .ingest(
            &json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
            true,
        )
        .unwrap_err();
    assert!(err.contains("Overloaded"), "{err}");
}

#[tokio::test]
async fn text_stream_that_ends_after_its_finish_reason_completes_without_done() {
    let text = json!({"choices":[{"delta":{"role":"assistant","content":"All done."},"finish_reason":null}]});
    let last = json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3}});
    // No [DONE], and the last event has no trailing newline either.
    let (base, server) = one_shot_server(
        "200 OK",
        "text/event-stream",
        format!("data: {text}\n\ndata: {last}"),
    )
    .await;
    let mut req = request("nvidia", "z-ai/glm-5.3");
    req.base_url = base;
    let sink = Sink::default();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    stream(&reqwest::Client::new(), &req, &sink, "no-done", &cancel)
        .await
        .unwrap();
    server.await.unwrap();
    let chunks = sink.0.lock().unwrap();
    let done = chunks.last().unwrap();
    assert!(done.done && done.tool_calls.is_none());
    assert!(done.native_turn.is_some());
    assert_eq!(done.output_tokens, Some(3));
    assert_eq!(
        chunks
            .iter()
            .map(|c| c.content.as_str())
            .collect::<String>(),
        "All done."
    );
}

#[tokio::test]
async fn openrouter_native_requests_carry_attribution_headers() {
    let client = reqwest::Client::new();
    let mut req = request("openrouter", "qwen/qwen3.8-27b:free");
    let last =
        json!({"choices":[{"delta":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]});
    let (base, server) = one_shot_server(
        "200 OK",
        "text/event-stream",
        format!("data: {last}\n\ndata: [DONE]\n\n"),
    )
    .await;
    req.base_url = base;
    let cancel = std::sync::atomic::AtomicBool::new(false);
    stream(&client, &req, &Sink::default(), "openrouter", &cancel)
        .await
        .unwrap();
    let (head, _) = server.await.unwrap();
    assert!(head.contains("http-referer: https://aeroftp.app"), "{head}");
    assert!(head.contains("x-title: aeroftp"), "{head}");

    let reply =
        json!({"choices":[{"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]})
            .to_string();
    let (base, server) = one_shot_server("200 OK", "application/json", reply).await;
    req.base_url = base;
    assert_eq!(call(&client, &req).await.unwrap().content, "hi");
    let (head, _) = server.await.unwrap();
    assert!(head.contains("http-referer: https://aeroftp.app"), "{head}");
    assert!(head.contains("x-title: aeroftp"), "{head}");
}

/// The app sends `ollama` where no key is needed: it is not a secret, and cutting
/// it out would break the error. A short key of the user's is one, and its
/// letters can be in ordinary words: the error that has it is not shown, but for
/// its status.
#[test]
fn a_short_key_is_kept_out_of_the_error_and_ollama_is_not_a_key() {
    let clean = |text: &str, key| crate::ai::provider_error_text(text, Some(key), 500);
    let pull = "HTTP 401: pull from registry.ollama.ai refused";
    // Not in the text: nothing to hide.
    for key in ["ollama", " ollama ", "k3y-one", "", " "] {
        assert_eq!(clean(pull, key), pull, "{key}");
    }
    let status = "HTTP 401 Unauthorized: ";
    for (text, key) in [
        ("HTTP 401 Unauthorized: bad key k3y-one here", "k3y-one"),
        ("[401 Unauthorized] bad key k3y-one here", " k3y-one "),
        ("API error: HTTP 401 Unauthorized: k3y-one", "k3y-one"),
        ("HTTP 401 k3y-one: no", "k3y-one"),
        (r"HTTP 401: k3y\/one", "k3y/one"),
        ("HTTP 401: k3y%2Fone", "k3y/one"),
        ("HTTP 401: k3y%2fone", "k3y/one"),
        ("HTTP 401: k3y%2fon+", "k3y/on+"),
        ("HTTP 401: bad", "401"),
    ] {
        let shown = clean(text, key);
        assert!(shown.starts_with(status), "{text}: {shown}");
        assert!(!shown.contains("k3y") && !shown.contains("bad"), "{shown}");
        // A second pass, as over the error of a stream, changes nothing.
        assert_eq!(clean(&shown, key), shown, "{text}");
        assert_eq!(clean(&shown, "1"), shown, "{text}");
    }
    // Words with no status in front, and a number that is none.
    for text in [
        "bad key k3y-one",
        "HTTP 999 k3y-one",
        "see HTTP 401: k3y-one",
    ] {
        let shown = clean(text, "k3y-one");
        assert!(!shown.contains("k3y") && !shown.contains("HTTP"), "{shown}");
    }
    assert_eq!(
        clean("HTTP 401: bad key 12345678", "12345678"),
        "HTTP 401: bad key [REDACTED]"
    );
    // One long enough to be cut out, in the spellings a URL can have.
    for key in [
        "12345/678+",
        "12345%2F678%2B",
        "12345%2f678+",
        r"12345\/678+",
    ] {
        assert_eq!(
            clean(&format!("HTTP 401: bad key {key}"), "12345/678+"),
            "HTTP 401: bad key [REDACTED]",
            "{key}"
        );
    }
}

/// CodeRabbit on #1794: each key found was compared with each place of the key, so
/// a long answer that repeats it held the app for minutes.
#[test]
fn a_key_repeated_many_times_is_cut_out_at_once() {
    let line = "x-api-key: plainFake0fake refused\n";
    let start = std::time::Instant::now();
    let clean =
        crate::ai::provider_error_text(&line.repeat(40_000), Some("plainFake0fake"), usize::MAX);
    assert!(start.elapsed().as_secs() < 15, "{:?}", start.elapsed());
    assert_eq!(clean, "[REDACTED] refused\n".repeat(40_000));
    // Places that overlap, and one that reaches over two of the matches.
    let clean = crate::ai::sanitize_around("x-api-key: ab cd x-api-key: ef gh", |text| {
        let at = |word: &str| text.find(word);
        match (at("ab"), at("gh")) {
            (Some(from), Some(to)) => vec![from + 3..to, from..from + 4, to..to + 2],
            _ => Vec::new(),
        }
    });
    assert_eq!(clean, "[REDACTED]gh");
}

/// The key goes after the credentials that a label names: it can be in the label.
#[test]
fn a_key_that_is_in_a_label_does_not_keep_what_the_label_names() {
    let clean = crate::ai::provider_error_text(
        "401 x-fixture-api-key: FIXTURE-TOKEN and authorization: Basic FIXTURE-OTHER",
        Some("authorization"),
        500,
    );
    assert!(!clean.contains("FIXTURE-OTHER"), "{clean}");
    let clean = crate::ai::provider_error_text(
        "401 x-api-key: first-word second-word refused",
        Some("first-word second-word"),
        500,
    );
    assert!(!clean.contains("word"), "{clean}");
}

#[test]
fn provider_error_text_is_scrubbed_before_it_is_cut() {
    // A key that straddles the 500-byte cut must not leave its prefix behind.
    for key in [
        "Bearer sk-proj-abcdefghijklmnopqrstuvwxyz0123456789",
        "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789",
        "nvapi-abcdefghijklmnopqrstuvwxyz0123456789",
    ] {
        for offset in 470..500 {
            let body = format!("{} {key} rejected", "x".repeat(offset));
            let detail = error_detail(&body, None);
            assert!(detail.len() <= 500, "{offset}: {} bytes", detail.len());
            assert!(
                !detail.contains("proj-ab") && !detail.contains("nvapi-ab"),
                "{offset}: {}",
                &detail[detail.len().saturating_sub(40)..]
            );
        }
    }
}

/// Whatever a provider repeats of the request, the key stays out of the error:
/// one no pattern knows, one written another way, one across the cut.
#[tokio::test]
async fn a_provider_that_repeats_the_key_does_not_put_it_in_the_error() {
    let neon = concat!("nt_live_", "Fake0fake_Fake1fake_Fake2fake");
    let google = concat!("AI", "zaFake0fake_Fake1fake_Fake2fake");
    for (kind, key, said) in [
        ("custom", "plainFake0fake", "plainFake0fake".to_string()),
        (
            "custom",
            "Fake/0fake+1fake=",
            r"Fake\/0fake+1fake=".to_string(),
        ),
        (
            "custom",
            "Fake/0fake+1fake=",
            "Fake%2F0fake%2B1fake%3D".to_string(),
        ),
        ("google", google, google.to_string()),
        ("custom", "Fake0f", "Fake0f".to_string()),
        ("custom", neon, format!("{}{neon}", "x".repeat(185))),
        (
            "custom",
            "plainFake0fake",
            format!("{}plainFake0fake", "x".repeat(490)),
        ),
    ] {
        let clean = |error: &str| {
            let error = error.to_ascii_lowercase();
            assert!(error.contains("401"), "{kind}: {error}");
            assert!(!error.contains("fake"), "{kind}: {error}");
        };
        let mut reply = format!("401: no such key {said} here");
        if kind == "google" {
            reply = json!({"error": {"message": reply}}).to_string();
        }
        let html = "text/html";
        let (base, server) = one_shot_server("401 Unauthorized", html, reply.clone()).await;
        let mut req = request(kind, "m");
        let listed =
            crate::ai::list_model_entries(&req.provider_type, &base, Some(key.into())).await;
        server.await.unwrap();
        clean(&listed.unwrap_err().to_string());

        req.api_key = Some(key.into());
        let (base, server) = one_shot_server("401 Unauthorized", html, reply.clone()).await;
        req.base_url = base;
        clean(
            &crate::ai::call_ai(req.clone())
                .await
                .unwrap_err()
                .to_string(),
        );
        server.await.unwrap();

        let (base, server) = one_shot_server("401 Unauthorized", html, reply).await;
        req.base_url = base;
        let sink = Sink::default();
        let failed = crate::ai_stream::ai_chat_stream_with_sink(&sink, req, "echoed-key")
            .await
            .unwrap_err();
        server.await.unwrap();
        clean(&failed);
        clean(&sink.0.lock().unwrap().last().unwrap().content);
    }
}

#[test]
fn responses_continuation_asks_for_reasoning_only_when_it_replays_some() {
    // A model without a reviewed reasoning contract.
    let mut req = request("openai", "gpt-4.1");
    req.use_responses_api = Some(true);
    let plain = json!([
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"checking"}]},
        {"type":"function_call","call_id":"c1","name":"inspect","arguments":"{}"}
    ]);
    let mut continuation = req.clone();
    continuation.messages.push(assistant(&continuation, plain));
    continuation.messages.push(result("c1", "ok"));
    let body = crate::openai_responses::build_request_body(&continuation, false).unwrap();
    assert!(body.get("include").is_none(), "{body}");

    // Reasoning in the replay proves the model reasons: ask for it from now on,
    // even though this item is dropped for lacking its encrypted content.
    let reasoned = json!([
        {"type":"reasoning","id":"rs_plain","summary":[]},
        {"type":"function_call","call_id":"c1","name":"inspect","arguments":"{}"}
    ]);
    let mut continuation = req.clone();
    continuation
        .messages
        .push(assistant(&continuation, reasoned));
    continuation.messages.push(result("c1", "ok"));
    let body = crate::openai_responses::build_request_body(&continuation, false).unwrap();
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
}

#[test]
fn empty_tool_calls_in_a_text_stream_do_not_require_done() {
    let req = request("nvidia", "z-ai/glm-5.3");
    let mut state = StreamState::default();
    for (delta, reason) in [
        (
            json!({"role":"assistant","content":"All ","tool_calls":[]}),
            None,
        ),
        (json!({"content":"done.","tool_calls":[]}), Some("stop")),
    ] {
        state
            .ingest(
                &json!({"choices":[{"delta":delta,"finish_reason":reason}]}),
                false,
            )
            .unwrap();
    }
    state.end_of_stream(false);
    let parsed = state.finish(&req).unwrap();
    assert_eq!(parsed.content, "All done.");
    assert!(parsed.tool_calls.is_none());
}

#[test]
fn a_tool_calls_finish_without_done_is_not_taken_for_text() {
    let req = request("nvidia", "z-ai/glm-5.3");
    let mut state = StreamState::default();
    state
        .ingest(
            &json!({"choices":[{"delta":{"role":"assistant","content":"Calling"},"finish_reason":"tool_calls"}]}),
            false,
        )
        .unwrap();
    state.end_of_stream(false);
    // The tool call deltas never arrived: this is not a finished answer.
    assert!(state.finish(&req).is_err());
}

#[tokio::test]
async fn anthropic_requests_reach_v1_messages_from_either_base_url_form() {
    let reply = json!({"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}).to_string();
    // claude-opus-5-5 takes the native transport, claude-sonnet-4-5 the legacy one.
    for model in ["claude-opus-5-5", "claude-sonnet-4-5"] {
        for (suffix, path) in [
            ("", "/v1/messages"),
            ("/", "/v1/messages"),
            ("/v1", "/v1/messages"),
            ("/v1/", "/v1/messages"),
            // A gateway prefix is used as configured.
            ("/gateway", "/gateway/messages"),
        ] {
            for stream in [false, true] {
                let (base, server) = if stream {
                    one_shot_server("200 OK", "text/event-stream", String::new()).await
                } else {
                    one_shot_server("200 OK", "application/json", reply.clone()).await
                };
                let mut req = request("anthropic", model);
                req.api_key = Some("fixture".into());
                req.base_url = format!("{}{suffix}", base.trim_end_matches("/v1"));
                if stream {
                    let sink = Sink::default();
                    let _ = crate::ai_stream::ai_chat_stream_with_sink(&sink, req, "url").await;
                } else {
                    let _ = crate::ai::call_ai(req).await;
                }
                let (head, _) = server.await.unwrap();
                let line = head.lines().next().unwrap_or_default().to_owned();
                assert!(
                    line.starts_with(&format!("post {path} ")),
                    "{model} {suffix:?} stream={stream}: {line}"
                );
            }
        }
    }
}

/// Every Anthropic model whose API refuses the sampling parameters and
/// `budget_tokens` is on the native contract, and the models that accept them
/// stay on the legacy one. The legacy adapter sends `temperature` and, with a
/// thinking budget, `budget_tokens`: on Opus 4.7, Opus 4.8, Opus 5, Sonnet 5,
/// Sonnet 5.5 and Haiku 5.5 each of those is a 400, so on that path they never
/// answered.
#[test]
fn anthropic_models_that_refuse_sampling_take_the_native_contract() {
    for model in [
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-opus-5-5",
        "claude-fable-5-1",
        "claude-opus-5-6",
        "claude-sonnet-5-6",
        "claude-fable-5-2",
    ] {
        assert!(modern_anthropic(&request("anthropic", model)), "{model}");
        assert_eq!(
            reasoning_efforts(&request("anthropic", model)),
            &["low", "medium", "high", "xhigh", "max"],
            "{model}"
        );
    }
    for model in [
        "claude-opus-4-6",
        "claude-sonnet-4-6",
        "claude-haiku-4-5-20251001",
        "claude-sonnet-4-5-20250929",
    ] {
        assert!(!modern_anthropic(&request("anthropic", model)), "{model}");
    }
    // The same name on another provider is not Anthropic's contract.
    assert!(!modern_anthropic(&request("openrouter", "claude-opus-4-8")));
}

/// The webview decides the turn shape from its own copy of the list; a model
/// in one list and not the other would send a native turn to the legacy
/// adapter, or the reverse.
#[test]
fn the_webview_and_the_backend_agree_on_the_native_anthropic_models() {
    let source = include_str!("../../src/components/DevTools/aiChatNativeTurn.ts");
    let decl = source
        .find("export const ANTHROPIC_NATIVE_MODELS")
        .expect("ANTHROPIC_NATIVE_MODELS in aiChatNativeTurn.ts");
    // The list opens at `= [`; the type annotation has its own `[]` before it.
    let start = decl + source[decl..].find("= [").expect("start of list");
    let list = &source[start..start + source[start..].find("];").expect("end of list")];
    let webview: std::collections::BTreeSet<&str> = list.split('\'').skip(1).step_by(2).collect();
    let backend: std::collections::BTreeSet<&str> =
        ANTHROPIC_NATIVE_MODELS.iter().copied().collect();
    assert_eq!(webview, backend);
}

/// One finished round in the neutral form the agent loop keeps: a call, its
/// result, then a second call answered through `tool_results`.
fn round(provider: &str, model: &str) -> AIRequest {
    let mut req = request(provider, model);
    for (role, extra) in [
        (
            "assistant",
            json!({"tool_calls_echo":[
                {"id":"a","name":"inspect","arguments":"{\"path\":\"/x\"}"},
                {"id":"b","name":"measure","arguments":"{}"}]}),
        ),
        ("tool", json!({"content":"first","tool_call_id":"a"})),
    ] {
        let mut message = json!({"role":role,"content":""});
        for (key, value) in extra.as_object().unwrap() {
            message[key] = value.clone();
        }
        req.messages.push(serde_json::from_value(message).unwrap());
    }
    req.tool_results =
        Some(serde_json::from_value(json!([{"tool_call_id":"b","content":"second"}])).unwrap());
    req
}

#[test]
fn every_dialect_pairs_a_tool_result_with_its_call() {
    let chat = chat_messages(&round("mistral", "m")).unwrap();
    assert_eq!(
        chat[1]["tool_calls"][0],
        json!({"id":"a","type":"function","function":{"name":"inspect","arguments":"{\"path\":\"/x\"}"}})
    );
    assert_eq!(
        chat[2..],
        [
            json!({"role":"tool","content":"first","tool_call_id":"a"}),
            json!({"role":"tool","content":"second","tool_call_id":"b"})
        ]
    );

    let anthropic = anthropic_messages(&round("anthropic", "claude-sonnet-4-6")).unwrap();
    assert_eq!(
        anthropic[1]["content"][0],
        json!({"type":"tool_use","id":"a","name":"inspect","input":{"path":"/x"}})
    );
    assert!(anthropic.iter().all(|m| m["role"] != "tool"));

    let gemini = gemini_contents(&round("google", "g")).unwrap();
    assert_eq!(
        gemini[1..],
        [
            json!({"role":"model","parts":[
                {"functionCall":{"name":"inspect","args":{"path":"/x"}}},
                {"functionCall":{"name":"measure","args":{}}}]}),
            // Both results in one content: Gemini counts them against the calls.
            json!({"role":"user","parts":[
                {"functionResponse":{"name":"inspect","response":{"result":"first"}}},
                {"functionResponse":{"name":"measure","response":{"result":"second"}}}]})
        ]
    );

    let ollama = ollama_messages(&round("ollama", "m")).unwrap();
    assert_eq!(
        ollama[1..],
        [
            json!({"role":"assistant","content":"","tool_calls":[
                {"function":{"name":"inspect","arguments":{"path":"/x"}}},
                {"function":{"name":"measure","arguments":{}}}]}),
            json!({"role":"tool","tool_name":"inspect","content":"first"}),
            json!({"role":"tool","tool_name":"measure","content":"second"})
        ]
    );
}

/// Tools of one level run side by side: three reads of three files finish in
/// any order, and without an id only the position says which answer is whose.
#[test]
fn results_go_back_in_the_order_of_their_calls() {
    let mut req = request("google", "g");
    let turn = json!([
        {"functionCall":{"name":"read","args":{"path":"/a"}}},
        {"functionCall":{"name":"read","args":{"path":"/b"}}}]);
    let (calls, native) = gemini_turn(&req, turn.as_array().unwrap().clone());
    let calls = calls.unwrap();
    let mut message = assistant(&req, json!(null));
    message.native_turn = native;
    message.tool_calls_echo = Some(
        calls
            .iter()
            .map(|call| {
                let echo =
                    json!({"id":call.id,"name":call.name,"arguments":call.arguments.to_string()});
                serde_json::from_value(echo).unwrap()
            })
            .collect(),
    );
    req.messages.extend([
        message,
        result(&calls[1].id, "B"),
        result(&calls[0].id, "A"),
    ]);
    let gemini = gemini_contents(&req).unwrap();
    assert_eq!(
        gemini[2]["parts"],
        json!([
            {"functionResponse":{"name":"read","response":{"result":"A"}}},
            {"functionResponse":{"name":"read","response":{"result":"B"}}}])
    );
    let ollama = ollama_messages(&req).unwrap();
    assert_eq!(
        (&ollama[2]["content"], &ollama[3]["content"]),
        (&json!("A"), &json!("B"))
    );
}

#[test]
fn gemini_gets_its_signature_back_and_never_its_thoughts() {
    let mut req = request("google", "g");
    let signed = json!({"functionCall":{"id":"own","name":"inspect"},"thoughtSignature":"opaque"});
    let unsigned = json!({"functionCall":{"name":"measure","args":{"n":1}}});
    let (calls, turn) = gemini_turn(
        &req,
        vec![
            json!({"text":"private","thought":true}),
            signed.clone(),
            unsigned.clone(),
        ],
    );
    let calls = calls.unwrap();
    // The first call has no arguments; the second no id of Gemini's.
    assert_eq!(
        (calls[0].id.as_str(), &calls[0].arguments),
        ("own", &json!({}))
    );
    assert_eq!(calls[1].id, "gemini_measure_2");
    let mut message = assistant(&req, json!(null));
    message.native_turn = turn;
    message.tool_calls_echo = Some(
        serde_json::from_value(json!([
            {"id":"own","name":"inspect","arguments":"{}"},
            {"id":"gemini_measure_2","name":"measure","arguments":"{\"n\":1}"}]))
        .unwrap(),
    );
    req.messages.extend([
        message,
        result("own", "one"),
        result("gemini_measure_2", "two"),
    ]);
    validate_history(&req).unwrap();
    let contents = gemini_contents(&req).unwrap();
    assert_eq!(
        contents[1],
        json!({"role":"model","parts":[signed, unsigned]})
    );
    assert_eq!(
        contents[2]["parts"],
        json!([
            {"functionResponse":{"id":"own","name":"inspect","response":{"result":"one"}}},
            {"functionResponse":{"name":"measure","response":{"result":"two"}}}])
    );
}

#[test]
fn a_gemini_answer_without_calls_carries_no_native_state() {
    let (calls, turn) = gemini_turn(&request("google", "g"), vec![json!({"text":"done"})]);
    assert!(calls.is_none() && turn.is_none());
}

/// Single precision turned 0.3 into 0.30000001192092896 on the wire. A model
/// that accepts one value only then refused it without naming the field, and
/// the request never went out again without it.
#[test]
fn sampling_values_go_out_as_the_user_wrote_them() {
    let body = chat_body(&request("nvidia", "m"), true).unwrap();
    assert_eq!(body["temperature"].to_string(), "0.3");
    assert_eq!(body["top_p"].to_string(), "0.4");
}

/// The same for an older Claude model: with thinking on, Anthropic refuses a
/// call that comes back without the signed thinking before it.
#[tokio::test]
async fn the_calls_of_an_older_claude_go_back_as_they_came() {
    let thinking = json!({"type":"thinking","thinking":"both files","signature":"signed"});
    let call = |id: &str, path: &str| json!({"type":"tool_use","id":id,"name":"inspect","input":{"path":path}});
    let blocks = json!([thinking, {"type":"text","text":""}, {"type":"text","text":"\n\n"}, call("one", "a"), call("two", "b")]);
    let mut events = Vec::new();
    for (index, block) in blocks.as_array().unwrap().iter().enumerate() {
        let (mut start, deltas) = (
            block.clone(),
            match block["type"].as_str().unwrap() {
                "thinking" => vec![
                    json!({"type":"thinking_delta","thinking":"both files"}),
                    json!({"type":"signature_delta","signature":"signed"}),
                ],
                "tool_use" => vec![
                    json!({"type":"input_json_delta","partial_json":block["input"].to_string()}),
                ],
                _ => vec![],
            },
        );
        for (field, empty) in [
            ("thinking", json!("")),
            ("signature", json!("")),
            ("input", json!({})),
        ] {
            if start.get(field).is_some() {
                start[field] = empty;
            }
        }
        events.push(json!({"type":"content_block_start","index":index,"content_block":start}));
        events.extend(
            deltas
                .into_iter()
                .map(|delta| json!({"type":"content_block_delta","index":index,"delta":delta})),
        );
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    events.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}));
    events.push(json!({"type":"message_stop"}));
    let stream = |events: &[Value]| {
        events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>()
    };
    let mut odd = events.clone();
    odd.insert(
        1,
        json!({"type":"content_block_delta","index":0,"delta":{"type":"new_delta"}}),
    );
    let whole = json!({"content":blocks,"stop_reason":"tool_use"}).to_string();
    for (streamed, holds, reply) in [
        (false, true, whole),
        (true, true, stream(&events)),
        // A piece this version does not know: no turn rather than a wrong one.
        (true, false, stream(&odd)),
    ] {
        let mut req = request("anthropic", "claude-haiku-4-5");
        req.api_key = Some("fixture-key".into());
        let (base, server) = one_shot_server("200 OK", "application/json", reply).await;
        req.base_url = base;
        let (calls, turn) = if streamed {
            let sink = Sink::default();
            crate::ai_stream::ai_chat_stream_with_sink(&sink, req.clone(), "claude-turn")
                .await
                .unwrap();
            let last = sink.0.lock().unwrap().last().unwrap().clone();
            (last.tool_calls.unwrap(), last.native_turn)
        } else {
            let answer = crate::ai::call_ai(req.clone()).await.unwrap();
            (answer.tool_calls.unwrap(), answer.native_turn)
        };
        server.await.unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(turn.is_some(), holds);
        let Some(turn) = turn else { continue };
        let mut message: crate::ai::ChatMessage =
            serde_json::from_value(json!({"role":"assistant","content":""})).unwrap();
        message.native_turn = Some(turn);
        req.messages
            .extend([message, result("one", "A"), result("two", "B")]);
        validate_history(&req).unwrap();
        // A later answer can come without its turn: its calls still pair.
        let mut later = req.clone();
        later.messages.push(
            serde_json::from_value(json!({"role":"assistant","content":"","tool_calls_echo":[
                {"id":"three","name":"inspect","arguments":"{}"}]}))
            .unwrap(),
        );
        assert!(validate_history(&later).is_err());
        later.messages.push(result("three", "C"));
        validate_history(&later).unwrap();
        let sent = anthropic_messages(&req).unwrap();
        assert_eq!(
            sent[1]["content"],
            json!([thinking, call("one", "a"), call("two", "b")])
        );
        assert_eq!(sent[2]["content"].as_array().unwrap().len(), 2);
    }
}

/// The providers behind the plain Chat Completions readers got their results
/// back as text, without the calls: a model then repeated one, and read only
/// the last of the results approved one by one.
#[tokio::test]
async fn the_calls_of_a_chat_answer_go_back_as_they_came() {
    let signature = json!({"google":{"thought_signature":"opaque"}});
    let calls = json!([
        {"index":0,"id":"own","type":"function","function":{"name":"inspect","arguments":"{\"path\":\"a\"}"}},
        {"index":1,"type":"function","function":{"name":"inspect","arguments":"{}"},"extra_content":signature},
        {"index":2,"id":"own","type":"function","function":{"name":"inspect","arguments":"{\"path\":\"c\"}"}},
    ]);
    let pieces = [
        json!({"choices":[{"delta":{"role":"assistant","reasoning_content":"both ","reasoning":"both "}}]}),
        json!({"choices":[{"delta":{"reasoning_content":"files","reasoning":"files","content":"Look"}}]}),
        json!({"choices":[{"delta":{"content":"ing","tool_calls":calls}}]}),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
    ]
    .map(|piece| format!("data: {piece}\n\n"))
    .concat();
    let whole = json!({"choices":[{"message":{"role":"assistant","content":"Looking",
        "reasoning_content":"both files","tool_calls":calls},"finish_reason":"tool_calls"}]});
    for (streamed, reply) in [
        (false, whole.to_string()),
        (true, format!("{pieces}data: [DONE]\n\n")),
        (true, pieces),
    ] {
        // A Neon host is saved bare, and its requests are built on its `/v1`.
        let mut req = request("neon", "m");
        req.api_key = Some("fixture-key".into());
        let (base, server) = one_shot_server("200 OK", "application/json", reply).await;
        req.base_url = base.replace("/v1", "");
        let (calls, turn) = if streamed {
            let sink = Sink::default();
            crate::ai_stream::ai_chat_stream_with_sink(&sink, req.clone(), "chat-turn")
                .await
                .unwrap();
            let last = sink.0.lock().unwrap().last().unwrap().clone();
            (last.tool_calls.unwrap(), last.native_turn)
        } else {
            let answer = crate::ai::call_ai(req.clone()).await.unwrap();
            (answer.tool_calls.unwrap(), answer.native_turn)
        };
        server.await.unwrap();
        let ids: Vec<&str> = calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids[0], "own");
        assert_ne!(ids[1], ids[2]);
        for made in &ids[1..] {
            assert!(made.len() == 9 && made.chars().all(|c| c.is_ascii_alphanumeric()));
        }

        let (base, server) = one_shot_server("200 OK", "application/json", whole.to_string()).await;
        req.base_url = base.replace("/v1", "");
        let mut turn = turn.expect("the turn of the calls");
        turn.endpoint = base;
        let mut message: crate::ai::ChatMessage =
            serde_json::from_value(json!({"role":"assistant","content":"Looking"})).unwrap();
        message.native_turn = Some(turn);
        req.messages.push(message);
        req.messages
            .extend(ids.iter().map(|id| result(id, "contents")));
        if streamed {
            // The answer is no stream, so it ends in an error, but not in ours.
            let sink = Sink::default();
            let error = crate::ai_stream::ai_chat_stream_with_sink(&sink, req.clone(), "back")
                .await
                .unwrap_err();
            assert!(!error.contains("Native turn"), "{error}");
        } else {
            crate::ai::call_ai(req.clone()).await.unwrap();
        }
        let sent = server.await.unwrap().1;
        assert_eq!(
            sent["messages"][1],
            json!({"role":"assistant","content":"Looking","reasoning_content":"both files","tool_calls":[
                {"id":"own","type":"function","function":{"name":"inspect","arguments":"{\"path\":\"a\"}"}},
                {"id":ids[1],"type":"function","function":{"name":"inspect","arguments":"{}"},"extra_content":signature},
                {"id":ids[2],"type":"function","function":{"name":"inspect","arguments":"{\"path\":\"c\"}"}},
            ]})
        );
        for (index, id) in ids.iter().enumerate() {
            assert_eq!(sent["messages"][index + 2]["tool_call_id"], *id);
        }
    }
}

/// The calls of a Chat Completions reply, and the message that goes back with
/// their results.
async fn chat_turn(streamed: bool, reply: String) -> Result<(Vec<AIToolCall>, Value), String> {
    let mut req = request("custom", "m");
    req.api_key = Some("fixture-key".into());
    let (base, server) = one_shot_server("200 OK", "application/json", reply).await;
    req.base_url = base;
    let (calls, turn) = if streamed {
        let sink = Sink::default();
        crate::ai_stream::ai_chat_stream_with_sink(&sink, req, "one-turn").await?;
        let last = sink.0.lock().unwrap().last().unwrap().clone();
        (last.tool_calls, last.native_turn)
    } else {
        let answer = crate::ai::call_ai(req).await.map_err(|e| e.to_string())?;
        (answer.tool_calls, answer.native_turn)
    };
    server.await.unwrap();
    Ok((
        calls.unwrap_or_default(),
        turn.map(|turn| turn.payload).unwrap_or_default(),
    ))
}

/// What an older Claude called goes back with the arguments its tool ran with,
/// however the server wrote them: Anthropic refuses an input that is no object.
#[tokio::test]
async fn the_input_of_an_older_claude_goes_back_as_the_tool_ran_with_it() {
    let path = json!({"path":"/x"});
    let twice = json!(path.to_string());
    for (sent, want) in [
        (json!(null), json!({})),
        (json!([]), json!({})),
        (twice, path.clone()),
        (path.clone(), path),
    ] {
        let block =
            |input: &Value| json!({"type":"tool_use","id":"one","name":"inspect","input":input});
        let whole = json!({"content":[block(&sent)],"stop_reason":"tool_use"}).to_string();
        let stream = |input: &Value, pieces: &[String]| {
            let mut events =
                vec![json!({"type":"content_block_start","index":0,"content_block":block(input)})];
            events.extend(pieces.iter().map(|piece| json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":piece}})));
            events.push(json!({"type":"content_block_stop","index":0}));
            events.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}));
            events.push(json!({"type":"message_stop"}));
            let events = events.iter().map(|event| format!("data: {event}\n\n"));
            events.collect::<String>()
        };
        let last_line_open = stream(&sent, &[]).trim_end().to_string();
        for (streamed, reply) in [
            (false, whole),
            (true, stream(&json!({}), &[sent.to_string()])),
            // The connection closes with no line break after `message_stop`.
            (true, last_line_open),
            // Whole where the call opens, with nothing after.
            (true, stream(&sent, &[])),
            (true, stream(&sent, &[String::new()])),
        ] {
            let mut req = request("anthropic", "claude-haiku-4-5");
            req.api_key = Some("fixture-key".into());
            let (base, server) = one_shot_server("200 OK", "application/json", reply.clone()).await;
            req.base_url = base;
            let (calls, turn) = if streamed {
                let sink = Sink::default();
                let ended = crate::ai_stream::ai_chat_stream_with_sink(&sink, req, "input").await;
                ended.expect(&reply);
                let last = sink.0.lock().unwrap().last().unwrap().clone();
                (last.tool_calls, last.native_turn)
            } else {
                let answer = crate::ai::call_ai(req).await.expect(&reply);
                (answer.tool_calls, answer.native_turn)
            };
            server.await.unwrap();
            assert_eq!(calls.unwrap()[0].arguments, want, "{reply}");
            assert_eq!(turn.unwrap().payload[0]["input"], want, "{reply}");
        }
    }
}

/// CodeRabbit on #1794: a call without a name or an id was left out of the calls that
/// run and kept in the turn that goes back, which then waited for its result.
#[tokio::test]
async fn a_nameless_call_of_an_older_claude_runs_nothing() {
    let block = |field: &str| {
        let mut block = json!({"type":"tool_use","id":"two","name":"inspect","input":{}});
        block.as_object_mut().unwrap().remove(field);
        block
    };
    let good = json!({"type":"tool_use","id":"one","name":"inspect","input":{}});
    for missing in ["name", "id"] {
        let blocks = [good.clone(), block(missing)];
        let whole = json!({"content":blocks,"stop_reason":"tool_use"}).to_string();
        let mut events = Vec::new();
        for (index, block) in blocks.iter().enumerate() {
            events.push(json!({"type":"content_block_start","index":index,"content_block":block}));
            events.push(json!({"type":"content_block_stop","index":index}));
        }
        events.push(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}));
        events.push(json!({"type":"message_stop"}));
        let events = events.iter().map(|event| format!("data: {event}\n\n"));
        for (streamed, reply) in [(false, whole), (true, events.collect::<String>())] {
            let mut req = request("anthropic", "claude-haiku-4-5");
            req.api_key = Some("fixture-key".into());
            let (base, server) = one_shot_server("200 OK", "application/json", reply.clone()).await;
            req.base_url = base;
            let refused = if streamed {
                let sink = Sink::default();
                let ended =
                    crate::ai_stream::ai_chat_stream_with_sink(&sink, req, "nameless").await;
                let told = sink.0.lock().unwrap();
                ended.is_err() && told.iter().all(|chunk| chunk.tool_calls.is_none())
            } else {
                crate::ai::call_ai(req).await.is_err()
            };
            server.await.unwrap();
            assert!(refused, "without {missing}: {reply}");
        }
    }
}

/// Every gateway has its own place for the signature of Gemini, and refuses the
/// next request without it: Databricks, behind Neon, writes `thoughtSignature`
/// beside the call, and Kilo `reasoning_details` beside the message.
#[tokio::test]
async fn what_a_server_adds_to_a_call_goes_back_with_it() {
    let call = |index: u64, id: &str| {
        json!({"index":index,"id":id,"type":"function","unset":null,"thoughtSignature":format!("sign-{id}"),
            "function":{"name":"inspect","arguments":"{}","provider_specific_fields":{"of":id}}})
    };
    let echo = |id: &str| {
        json!({"id":id,"type":"function","thoughtSignature":format!("sign-{id}"),
            "function":{"name":"inspect","arguments":"{}","provider_specific_fields":{"of":id}}})
    };
    let details = json!([
        {"type":"reasoning.text","text":"both ","index":0},
        {"type":"reasoning.encrypted","data":"opaque","id":"one"},
    ]);
    // Indexes that do not start from zero leave no empty call before the first.
    let whole = json!({"choices":[{"message":{"content":null,"reasoning_details":details,
        "tool_calls":[call(1, "one"), call(2, "two")]},"finish_reason":"tool_calls"}]});
    let pieces = [
        json!({"reasoning_details":[details[0]]}),
        json!({"reasoning_details":[details[1]],"tool_calls":[call(1, "one")]}),
        // The rest of a call can say again, empty, what came before.
        json!({"tool_calls":[{"index":1,"id":"","thoughtSignature":"","function":{"name":"","arguments":" "}}, call(2, "two")]}),
    ]
    .map(|delta| format!("data: {}\n\n", json!({"choices":[{"delta":delta}]})))
    .concat();
    for (streamed, reply) in [
        (false, whole.to_string()),
        (true, format!("{pieces}data: [DONE]\n\n")),
    ] {
        let (calls, message) = chat_turn(streamed, reply).await.unwrap();
        let ids: Vec<&str> = calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["one", "two"], "{streamed}");
        assert_eq!(
            message,
            json!({"role":"assistant","content":"","reasoning_details":details,"tool_calls":[echo("one"), echo("two")]}),
            "{streamed}"
        );
    }
}

/// Kilo drops the thinking of Claude that has no signature, and a stream signs
/// only its last piece: sent back in pieces, it kept a signature for nothing.
#[tokio::test]
async fn streamed_reasoning_details_go_back_as_whole_blocks() {
    let text = |text: Value, signature: Value| json!({"type":"reasoning.text","text":text,"signature":signature,"format":"anthropic-claude-v1","index":0});
    let summary = |text: &str| json!({"type":"reasoning.summary","summary":text});
    let encrypted = |data: &str| json!({"type":"reasoning.encrypted","data":data});
    let unknown = |text: &str| json!({"type":"reasoning.new","text":text});
    let sent = [
        json!({"type":"reasoning.text","text":"both "}),
        text(json!("files"), Value::Null),
        text(Value::Null, json!("signed")),
        text(json!("then "), Value::Null),
        encrypted("one"),
        encrypted("two"),
        text(json!("again"), json!("signed too")),
        summary("in "),
        summary("short"),
        unknown("a"),
        unknown("b"),
    ];
    let whole = [
        text(json!("both files"), json!("signed")),
        text(json!("then "), Value::Null),
        encrypted("one"),
        encrypted("two"),
        text(json!("again"), json!("signed too")),
        summary("in short"),
        unknown("a"),
        unknown("b"),
    ];
    let calls = json!([{"index":0,"id":"one","type":"function","function":{"name":"inspect","arguments":"{}"}}]);
    let piece = |delta: Value| format!("data: {}\n\n", json!({"choices":[{"delta":delta}]}));
    let pieces: String = sent
        .iter()
        .map(|detail| piece(json!({"reasoning_details":[detail]})))
        .collect();
    let stream = format!(
        "{pieces}{}data: [DONE]\n\n",
        piece(json!({"tool_calls":calls}))
    );
    let (_, message) = chat_turn(true, stream).await.unwrap();
    assert_eq!(message["reasoning_details"], json!(whole));

    // Two blocks in a row stay two, each with its own signature.
    for field in ["id", "index"] {
        let block = |of: u64, text: &str, signature: Value| {
            let mut block = json!({"type":"reasoning.text","text":text,"signature":signature});
            block[field] = if field == "id" {
                json!(format!("block-{of}"))
            } else {
                json!(of)
            };
            block
        };
        let sent = [
            block(1, "one ", Value::Null),
            block(1, "block", Value::Null),
            block(2, "another", Value::Null),
            block(2, "", json!("signed")),
        ];
        let pieces: String = sent
            .iter()
            .map(|detail| piece(json!({"reasoning_details":[detail]})))
            .collect();
        let stream = format!(
            "{pieces}{}data: [DONE]\n\n",
            piece(json!({"tool_calls":calls}))
        );
        let (_, message) = chat_turn(true, stream).await.unwrap();
        let whole = [
            block(1, "one block", Value::Null),
            block(2, "another", json!("signed")),
        ];
        assert_eq!(message["reasoning_details"], json!(whole), "{field}");
    }

    // A whole reply is already as the server wants it back.
    let reply = json!({"choices":[{"message":{"reasoning_details":sent,"tool_calls":calls},"finish_reason":"tool_calls"}]});
    let (_, message) = chat_turn(false, reply.to_string()).await.unwrap();
    assert_eq!(message["reasoning_details"], json!(sent));
}

/// No tool answers to no name, and a provider can refuse the call when it comes back.
#[tokio::test]
async fn a_call_without_a_name_ends_the_reply() {
    for (id, arguments) in [("one", "{}"), ("one", "null"), ("one", ""), ("", "{}")] {
        let calls = json!([{"index":0,"id":id,"type":"function","function":{"name":"","arguments":arguments}}]);
        let whole =
            json!({"choices":[{"message":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
        let piece =
            json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
        for (streamed, reply) in [
            (false, whole.to_string()),
            (true, format!("data: {piece}\n\n")),
        ] {
            let error = chat_turn(streamed, reply).await.expect_err("no name");
            assert!(error.contains("did not arrive whole"), "{error}");
        }
    }
}

/// A call that says nothing at all is left out, and the fields of the others
/// stay with their own call.
#[tokio::test]
async fn an_empty_call_does_not_stop_the_others() {
    let call = |index: u64, id: &str| {
        json!({"index":index,"id":id,"type":"function","thoughtSignature":format!("sign-{id}"),
            "function":{"name":"inspect","arguments":"{}"}})
    };
    let empty = |index: u64| json!({"index":index,"id":"","type":"function","function":{"name":"","arguments":""}});
    let calls = json!([call(0, "one"), empty(1), call(2, "two"), empty(3)]);
    let whole = json!({"choices":[{"message":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
    let piece = json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
    for (streamed, reply) in [
        (false, whole.to_string()),
        (true, format!("data: {piece}\n\n")),
    ] {
        let (calls, message) = chat_turn(streamed, reply).await.unwrap();
        assert_eq!(calls.len(), 2);
        let echoes = message["tool_calls"].as_array().unwrap();
        assert_eq!(echoes.len(), 2);
        for (echo, id) in echoes.iter().zip(["one", "two"]) {
            assert_eq!(echo["id"], id);
            assert_eq!(echo["thoughtSignature"], format!("sign-{id}"));
        }
    }
}

/// The same for an entry without the fields a call must have, beside a good one.
#[tokio::test]
async fn an_entry_without_fields_does_not_stop_the_others() {
    let good = json!({"index":0,"id":"one","type":"function","function":{"name":"inspect","arguments":"{}"}});
    for bare in [
        json!({}),
        json!({"index":1,"function":{}}),
        json!({"index":1,"function":null}),
    ] {
        for calls in [json!([good, bare]), json!([bare, good])] {
            let whole =
                json!({"choices":[{"message":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
            let (calls, message) = chat_turn(false, whole.to_string())
                .await
                .unwrap_or_else(|error| panic!("{bare}: {error}"));
            assert_eq!((calls.len(), calls[0].id.as_str()), (1, "one"), "{bare}");
            assert_eq!(message["tool_calls"].as_array().unwrap().len(), 1, "{bare}");
        }
    }
}

/// A server can close without the last newline: the call in that line was lost.
#[tokio::test]
async fn a_call_in_the_last_line_of_a_stream_is_read() {
    let piece = json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
        {"index":0,"id":"one","type":"function","function":{"name":"inspect","arguments":"{}"}}]}}]});
    let (calls, message) = chat_turn(true, format!("data: {piece}")).await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(message["tool_calls"][0]["id"], "one");
}

/// Some servers write the arguments as an object and not as its text. A stream
/// lost them and ran the tool without any; a whole reply was refused.
#[tokio::test]
async fn arguments_written_as_an_object_reach_the_tool() {
    let of = |arguments: Option<&Value>| {
        let mut call =
            json!({"index":0,"id":"one","type":"function","function":{"name":"inspect"}});
        if let Some(arguments) = arguments {
            call["function"]["arguments"] = arguments.clone();
        }
        call
    };
    let whole = |call: &Value| {
        json!({"choices":[{"message":{"tool_calls":[call]},"finish_reason":"tool_calls"}]})
            .to_string()
    };
    let stream = |calls: &[Value]| {
        let pieces = calls.iter().map(|call| {
            let piece = json!({"choices":[{"delta":{"tool_calls":[call]}}]});
            format!("data: {piece}\n\n")
        });
        pieces.collect::<String>() + "data: [DONE]\n\n"
    };
    let (path, text) = (json!({"path":"/x"}), json!("{\"path\":\"/x\"}"));
    for (sent, want) in [
        (Some(&path), &path),
        (Some(&text), &path),
        (Some(&Value::Null), &json!({})),
        // The empty object of PHP.
        (Some(&json!([])), &json!({})),
        (Some(&json!("[]")), &json!({})),
        (None, &json!({})),
    ] {
        let call = of(sent);
        // Some servers repeat the call in a last piece that has nothing more to say.
        let nothing = [
            of(Some(&json!(""))),
            of(None),
            of(Some(&Value::Null)),
            of(Some(&json!([]))),
        ];
        let repeated = [std::slice::from_ref(&call), nothing.as_slice()].concat();
        let opened = [of(Some(&json!({}))), call.clone(), of(Some(&json!({})))];
        for (streamed, reply) in [
            (false, whole(&call)),
            (true, stream(std::slice::from_ref(&call))),
            (true, stream(&repeated)),
            (true, stream(&opened)),
        ] {
            let (calls, message) = chat_turn(streamed, reply).await.unwrap();
            assert_eq!(calls[0].arguments, *want, "{sent:?}");
            // They go back as text, the only form every server takes.
            let back = message["tool_calls"][0]["function"]["arguments"].as_str();
            assert_eq!(back, Some(want.to_string().as_str()), "{sent:?}");
        }
    }

    // All of them said again adds nothing, however each time is written.
    let two = json!({"path":"/x","depth":2});
    let written = json!("{ \"depth\": 2, \"path\": \"/x\" }");
    for pieces in [
        [&written, &two],
        [&two, &written],
        [&two, &two],
        [&written, &written],
    ] {
        let mut said = pieces.map(|piece| of(Some(piece)));
        for id in [json!("one"), json!(""), Value::Null] {
            said[1]["id"] = id;
            let reply = stream(&said);
            let (calls, _) = chat_turn(true, reply.clone()).await.expect(&reply);
            assert_eq!((calls.len(), &calls[0].arguments), (1, &two), "{reply}");
        }
    }

    // Any other type is no call, and two halves are never made one.
    let mut refused = Vec::new();
    for odd in [json!(["/x"]), json!("[\"/x\"]"), json!(7), json!(true)] {
        refused.push((false, whole(&of(Some(&odd)))));
        refused.push((true, stream(&[of(Some(&odd))])));
    }
    let (open, close) = (json!("{\"path\":"), json!("}"));
    for pieces in [
        vec![&path, &two],
        vec![&path, &written],
        vec![&text, &two],
        vec![&open, &path, &close],
    ] {
        let pieces: Vec<Value> = pieces.into_iter().map(|piece| of(Some(piece))).collect();
        refused.push((true, stream(&pieces)));
    }
    // Another id is another call, which a repeat would hide.
    for (first, second) in [(&path, &path), (&path, &text), (&text, &path)] {
        let mut other = of(Some(second));
        other["id"] = json!("two");
        refused.push((true, stream(&[of(Some(first)), other])));
    }
    for (streamed, reply) in refused {
        let error = chat_turn(streamed, reply.clone()).await.expect_err(&reply);
        assert!(
            error.contains("inspect") && error.contains("not run"),
            "{reply}: {error}"
        );
    }
}

/// Two calls in pieces of their own, neither with its place, were one: the
/// second tool ran with the arguments of the first.
#[tokio::test]
async fn a_call_without_a_place_does_not_take_the_arguments_of_another() {
    let call = |id: &str, name: &str, arguments: Value| json!({"id":id,"signed":id,"function":{"name":name,"arguments":arguments}});
    let stream = |deltas: &[Value]| {
        let pieces = deltas.iter().map(|calls| {
            let piece = json!({"choices":[{"delta":{"tool_calls":calls}}]});
            format!("data: {piece}\n\n")
        });
        pieces.collect::<String>() + "data: [DONE]\n\n"
    };
    let (x, y) = (json!("{\"path\":\"/x\"}"), json!("{\"path\":\"/y\"}"));
    let one = call("one", "inspect", x.clone());
    let unsaid = json!({"id":"two","signed":"two","function":{"name":"other"}});
    let two = |arguments: &Value| call("two", "other", arguments.clone());
    let half = json!({"function":{"arguments":"{\"path\":"}});
    let rest = json!({"function":{"arguments":"\"/y\"}"}});

    let (none, of_y) = (json!({}), json!({"path":"/y"}));
    let both = |second: &Value| {
        vec![
            ("one", "inspect", json!({"path":"/x"})),
            ("two", "other", second.clone()),
        ]
    };
    let mut three = both(&of_y);
    three.push(("three", "last", json!({})));
    let third = call("three", "last", json!(""));
    let cases = [
        // The second call, whole or in pieces, with arguments or without.
        (vec![json!([one]), json!([two(&y)])], both(&of_y)),
        (
            vec![
                json!([one]),
                json!([two(&json!(""))]),
                json!([half]),
                json!([rest]),
            ],
            both(&of_y),
        ),
        (vec![json!([one]), json!([two(&json!(""))])], both(&none)),
        (vec![json!([one]), json!([two(&Value::Null)])], both(&none)),
        (vec![json!([one]), json!([two(&json!({}))])], both(&none)),
        (vec![json!([one]), json!([unsaid])], both(&none)),
        // The same tool twice.
        (
            vec![json!([one]), json!([call("two", "inspect", y.clone())])],
            vec![
                ("one", "inspect", json!({"path":"/x"})),
                ("two", "inspect", of_y.clone()),
            ],
        ),
        // They stay in the order they came.
        (vec![json!([one]), json!([two(&y), third])], three.clone()),
        (vec![json!([one]), json!([two(&y)]), json!([third])], three),
        // Said again at the end, none of them runs twice.
        (
            vec![
                json!([one]),
                json!([two(&y)]),
                json!([one]),
                json!([two(&y)]),
            ],
            both(&of_y),
        ),
        (vec![json!([one, two(&y)]), json!([two(&y)])], both(&of_y)),
        // A server can give every piece of one call another id.
        (
            vec![
                json!([call("a", "inspect", json!(""))]),
                json!([call("b", "inspect", json!("{\"path\":"))]),
                json!([call("c", "inspect", json!("\"/x\"}"))]),
                json!([call("d", "inspect", json!(""))]),
                json!([{"id":"e","signed":"e","function":{"arguments":""}}]),
            ],
            vec![("e", "inspect", json!({"path":"/x"}))],
        ),
    ];
    for (deltas, want) in cases {
        let reply = stream(&deltas);
        let (calls, message) = chat_turn(true, reply.clone()).await.expect(&reply);
        let ran: Vec<_> = calls
            .iter()
            .map(|call| (call.id.as_str(), call.name.as_str(), call.arguments.clone()))
            .collect();
        assert_eq!(ran, want, "{reply}");
        // What goes back is what ran, each call with its own fields.
        let back: Vec<_> = want
            .iter()
            .map(|(id, name, arguments)| {
                json!({"id":id,"type":"function","signed":id,
                    "function":{"name":name,"arguments":arguments.to_string()}})
            })
            .collect();
        assert_eq!(message["tool_calls"], json!(back), "{reply}");
    }

    // Another tool is another call, also after an empty object or without an id.
    let nameless = json!({"function":{"name":"inspect","arguments":x}});
    let opened = call("one", "inspect", json!("{}"));
    for (first, path) in [(nameless, Some("/x")), (opened, None)] {
        let reply = stream(&[json!([first]), json!([two(&y)])]);
        let (calls, _) = chat_turn(true, reply.clone()).await.expect(&reply);
        assert_eq!(calls.len(), 2, "{reply}");
        assert_eq!(calls[0].arguments["path"].as_str(), path, "{reply}");
        assert_eq!(calls[1].arguments, of_y, "{reply}");
    }

    // A place the server says is the place of the call, whatever its id.
    let placed = [&one, &two(&y)].map(|call| {
        let mut call = call.clone();
        call["index"] = json!(0);
        json!([call])
    });
    let reply = stream(&placed);
    chat_turn(true, reply.clone()).await.expect_err(&reply);
}

/// The calls of a stream, each delta a list of pieces, that ends well.
fn deltas(deltas: &[Value]) -> String {
    let piece = |calls| json!({"choices":[{"delta":{"tool_calls":calls}}]});
    let pieces = deltas
        .iter()
        .map(|calls| format!("data: {}\n\n", piece(calls)));
    pieces.collect::<String>() + "data: [DONE]\n\n"
}

/// Pieces without a place: an id says which call a piece is of, whenever it
/// comes. Two calls opened empty gave the arguments of the second to the first,
/// a second call replaced the first, and one said again at the end ran twice.
#[tokio::test]
async fn pieces_without_a_place_find_their_call_by_id() {
    let piece = |id: &str, name: &str, arguments: &str| json!({"id":id,"function":{"name":name,"arguments":arguments}});
    let placed = |index: u64, mut piece: Value| {
        piece["index"] = json!(index);
        piece
    };
    let rest = |id: &str, arguments: &str| json!({"id":id,"function":{"arguments":arguments}});
    let bare = |arguments: &str| json!({"function":{"arguments":arguments}});
    let (x, y) = ("{\"path\":\"/x\"}", "{\"path\":\"/y\"}");
    let (of_x, of_y, none) = (json!({"path":"/x"}), json!({"path":"/y"}), json!({}));
    let deep = json!({"path":"/x","deep":true});
    let (one, two) = (piece("one", "inspect", ""), piece("two", "other", ""));
    let twin = piece("two", "inspect", "");
    let two_y = vec![("one", &none), ("two", &of_y)];
    let both = vec![("one", &of_x), ("two", &of_y)];
    let changing = [
        json!([piece("a", "inspect", "")]),
        json!([piece("b", "inspect", "{\"path\":")]),
        json!([piece("c", "inspect", "\"/x\"}")]),
    ];
    let cases = [
        // Opened empty, one by one or together, then filled by id.
        (
            vec![json!([one]), json!([two]), json!([rest("two", y)])],
            two_y.clone(),
        ),
        (
            vec![json!([one]), json!([twin]), json!([rest("two", y)])],
            two_y.clone(),
        ),
        (
            vec![json!([one, two]), json!([rest("two", y)])],
            two_y.clone(),
        ),
        (
            vec![
                json!([one, two]),
                json!([rest("two", y)]),
                json!([rest("one", x)]),
            ],
            both.clone(),
        ),
        // Without an id a piece is of the call before it, or of the one it is under.
        (
            vec![
                json!([one]),
                json!([twin]),
                json!([bare("{\"path\":")]),
                json!([bare("\"/y\"}")]),
            ],
            two_y.clone(),
        ),
        (
            vec![json!([one, two]), json!([bare(x), bare(y)])],
            both.clone(),
        ),
        (vec![json!([one, two]), json!([{}, bare(y)])], two_y.clone()),
        // Neither has arguments.
        (
            vec![json!([one]), json!([two])],
            vec![("one", &none), ("two", &none)],
        ),
        // The last payload says all of them again, with their places.
        (
            vec![
                json!([piece("one", "inspect", x)]),
                json!([piece("two", "inspect", y)]),
                json!([
                    placed(0, piece("one", "inspect", x)),
                    placed(1, piece("two", "inspect", y))
                ]),
            ],
            both.clone(),
        ),
        (
            vec![
                json!([piece("one", "inspect", x)]),
                json!([placed(1, piece("one", "inspect", x))]),
            ],
            vec![("one", &of_x)],
        ),
        // A place without an id is of the call that said it before.
        (
            vec![
                json!([placed(0, one.clone())]),
                json!([placed(1, two.clone())]),
                json!([placed(1, bare(y))]),
                json!([rest("one", x)]),
            ],
            both.clone(),
        ),
        // Nor does a name without an id go to the call of another tool.
        (
            vec![
                json!([one]),
                json!([two]),
                json!([{"function":{"name":"inspect","arguments":""}}]),
                json!([rest("two", y)]),
            ],
            two_y.clone(),
        ),
        // The id comes before a place not said yet.
        (
            vec![
                json!([one]),
                json!([two]),
                json!([placed(0, piece("two", "other", y))]),
            ],
            two_y.clone(),
        ),
        // With an id each, they stay in the order they came.
        (
            vec![
                json!([one]),
                json!([two]),
                json!([placed(0, rest("two", y))]),
                json!([placed(1, rest("one", x))]),
            ],
            both.clone(),
        ),
        // A server can leave out the place that is zero.
        (
            vec![
                json!([one]),
                json!([placed(1, two.clone())]),
                json!([placed(1, bare(y))]),
                json!([bare(x)]),
            ],
            both.clone(),
        ),
        // Every piece with an id of its own: one call, and the next one after it.
        (changing.to_vec(), vec![("c", &of_x)]),
        (
            [
                &changing[..],
                &[json!([piece("d", "inspect", "")]), json!([rest("e", "")])],
            ]
            .concat(),
            vec![("e", &of_x)],
        ),
        (
            [
                &changing[..],
                &[
                    json!([piece("d", "other", "")]),
                    json!([piece("e", "other", y)]),
                ],
            ]
            .concat(),
            vec![("c", &of_x), ("e", &of_y)],
        ),
        (
            vec![json!([piece("a", "inspect", "")]), json!([rest("b", x)])],
            vec![("b", &of_x)],
        ),
        (
            vec![
                json!([piece("a", "inspect", x)]),
                json!([piece("b", "inspect", "")]),
                json!([rest("c", "")]),
            ],
            vec![("c", &of_x)],
        ),
        // The id comes after the name.
        (
            vec![
                json!([{"function":{"name":"inspect","arguments":""}}]),
                json!([piece("one", "inspect", x)]),
            ],
            vec![("one", &of_x)],
        ),
        // As many pieces as calls, after a delta with fewer.
        (
            vec![
                json!([one, two]),
                json!([rest("two", "{\"path\":")]),
                json!([bare(x), bare("\"/y\"}")]),
            ],
            both.clone(),
        ),
        (
            vec![
                json!([one, two]),
                json!([{}, bare(y)]),
                json!([bare(x), {}]),
            ],
            both.clone(),
        ),
        // The same call twice is one.
        (
            vec![json!([piece("0", "inspect", x), piece("0", "inspect", x)])],
            vec![("0", &of_x)],
        ),
        // So it is with other spaces, its fields in another order, or as an object.
        (
            vec![json!([
                piece("0", "inspect", x),
                piece("0", "inspect", "{ \"path\": \"/x\" }")
            ])],
            vec![("0", &of_x)],
        ),
        (
            vec![json!([
                piece("0", "inspect", "{\"path\":\"/x\",\"deep\":true}"),
                piece("0", "inspect", "{\"deep\":true,\"path\":\"/x\"}")
            ])],
            vec![("0", &deep)],
        ),
        (
            vec![json!([
                piece("0", "inspect", "{ \"path\": \"/x\" }"),
                {"id":"0","function":{"name":"inspect","arguments":{"path":"/x"}}}
            ])],
            vec![("0", &of_x)],
        ),
        // A piece with nothing but the id is not a call of its own.
        (
            vec![json!([{"id":"0"}, piece("0", "inspect", x)])],
            vec![("0", &of_x)],
        ),
        (
            vec![json!([piece("0", "inspect", x), {"id":"0"}])],
            vec![("0", &of_x)],
        ),
        // Nor is one without a name.
        (vec![json!([one, rest("one", x)])], vec![("one", &of_x)]),
        // What was opened empty is filled, though its id comes back at once.
        (
            vec![json!([one, piece("one", "inspect", x)])],
            vec![("one", &of_x)],
        ),
        // A delta whose list of calls is empty is no delta of calls.
        (
            vec![
                json!([piece("one", "inspect", x)]),
                json!([two]),
                json!([]),
                json!([bare(y)]),
            ],
            both.clone(),
        ),
        // Another id on every piece, with two calls open at once.
        (
            vec![
                json!([piece("1", "inspect", ""), piece("2", "other", "")]),
                json!([piece("3", "inspect", "{\"path\":")]),
                json!([piece("4", "inspect", "\"/x\"}")]),
                json!([piece("5", "other", "{\"path\":")]),
                json!([piece("6", "other", "\"/y\"}")]),
            ],
            vec![("4", &of_x), ("6", &of_y)],
        ),
        (
            vec![
                json!([piece("1", "inspect", ""), piece("2", "other", "")]),
                json!([piece("3", "inspect", "{\"path\":")]),
                json!([piece("4", "other", "{\"path\":")]),
                json!([piece("5", "inspect", "\"/x\"}")]),
                json!([piece("6", "other", "\"/y\"}")]),
            ],
            vec![("5", &of_x), ("6", &of_y)],
        ),
        // One after the other, one without arguments stays apart from the next of
        // the same tool, whatever comes between them.
        (
            vec![
                json!([piece("1", "inspect", "")]),
                json!([piece("2", "other", "{\"path\":")]),
                json!([piece("3", "other", "\"/x\"}")]),
                json!([piece("4", "inspect", y)]),
            ],
            vec![("1", &none), ("3", &of_x), ("4", &of_y)],
        ),
        (
            vec![
                json!([piece("1", "inspect", "")]),
                json!([piece("2", "other", "{\"path\":")]),
                json!([piece("3", "other", "\"/x\"}")]),
                json!([piece("4", "inspect", "")]),
            ],
            vec![("1", &none), ("3", &of_x), ("4", &none)],
        ),
        (
            vec![
                json!([piece("1", "inspect", "")]),
                json!([piece("2", "other", "")]),
                json!([piece("3", "inspect", "{\"path\":")]),
                json!([piece("4", "inspect", "\"/y\"}")]),
            ],
            vec![("1", &none), ("2", &none), ("4", &of_y)],
        ),
        (
            vec![
                json!([{"id":"1","function":{"name":"inspect","arguments":{}}}]),
                json!([piece("2", "other", "{\"path\":")]),
                json!([piece("3", "other", "\"/x\"}")]),
                json!([piece("4", "inspect", y)]),
            ],
            vec![("1", &none), ("3", &of_x), ("4", &of_y)],
        ),
        // Those opened together and whole are not opened again.
        (
            vec![
                json!([piece("1", "inspect", x), piece("2", "inspect", y)]),
                json!([piece("3", "other", "{\"path\":")]),
                json!([piece("4", "other", "\"/x\"}")]),
                json!([piece("5", "inspect", x)]),
            ],
            vec![("1", &of_x), ("2", &of_y), ("4", &of_x), ("5", &of_x)],
        ),
        // One that is whole is not opened again.
        (
            vec![
                json!([piece("1", "inspect", "{\"path\":")]),
                json!([piece("2", "inspect", "\"/x\"}")]),
                json!([piece("3", "other", "{}")]),
                json!([piece("4", "inspect", y)]),
                json!([piece("5", "other", "{}")]),
                json!([piece("6", "inspect", x)]),
            ],
            vec![
                ("2", &of_x),
                ("3", &none),
                ("4", &of_y),
                ("5", &none),
                ("6", &of_x),
            ],
        ),
        // Two calls without a place, and a third with one.
        (
            vec![
                json!([piece("one", "inspect", x)]),
                json!([piece("two", "inspect", y)]),
                json!([placed(2, piece("three", "inspect", y))]),
            ],
            vec![("one", &of_x), ("two", &of_y), ("three", &of_y)],
        ),
    ];
    for (sent, want) in cases {
        let reply = deltas(&sent);
        let (calls, message) = chat_turn(true, reply.clone()).await.expect(&reply);
        let ran: Vec<_> = calls
            .iter()
            .map(|call| (call.id.as_str(), &call.arguments))
            .collect();
        assert_eq!(ran, want, "{reply}");
        let back = message["tool_calls"].as_array().unwrap();
        let back: Vec<_> = back
            .iter()
            .map(|call| call["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            back,
            want.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            "{reply}"
        );
    }

    // One id for every call: two whole ones together are two, and the second gets
    // an id of its own to go back with.
    for (first, was, tool, arguments, args) in [
        (x, &of_x, "inspect", y, &of_y),
        (x, &of_x, "other", x, &of_x),
        ("", &none, "other", x, &of_x),
    ] {
        let twins = deltas(&[json!([
            piece("0", "inspect", first),
            piece("0", tool, arguments)
        ])]);
        let (calls, _) = chat_turn(true, twins).await.expect(tool);
        let ran: Vec<_> = calls
            .iter()
            .map(|call| (call.name.as_str(), &call.arguments))
            .collect();
        assert_eq!(ran, [("inspect", was), (tool, args)]);
        assert_ne!(calls[0].id, calls[1].id);
    }

    // What comes later under that one id goes to the call of its tool.
    let (more, more_y) = (piece("0", "inspect", ""), piece("0", "other", ""));
    for (first, was, later) in [
        ("", &none, json!([more_y])),
        ("", &none, json!([more, more_y])),
        (x, &of_x, json!([more, more_y])),
        (x, &of_x, json!([more_y, more])),
    ] {
        let opened = json!([piece("0", "inspect", first), piece("0", "other", y)]);
        let reply = deltas(&[opened, later]);
        let (calls, _) = chat_turn(true, reply.clone()).await.expect(&reply);
        let ran: Vec<_> = calls
            .iter()
            .map(|call| (call.name.as_str(), &call.arguments))
            .collect();
        assert_eq!(ran, [("inspect", was), ("other", &of_y)], "{reply}");
    }

    // The first is contained in the second: said again longer, or another call.
    for first in ["{}", x] {
        let longer = piece("0", "inspect", "{\"path\":\"/x\",\"deep\":true}");
        let reply = deltas(&[json!([piece("0", "inspect", first), longer])]);
        let error = chat_turn(true, reply.clone()).await.expect_err(&reply);
        assert!(error.contains("not run"), "{reply}: {error}");
    }

    // One id for every call, and only some of them say their place. Two places are
    // two calls and two tools are two calls, whatever comes later under that id.
    let (list, other) = (
        |arguments: &str| piece("0", "inspect", arguments),
        |arguments: &str| piece("0", "other", arguments),
    );
    let empty_and_x = [json!([placed(0, list(""))]), json!([placed(1, list(x))])];
    let x_and_y = [json!([placed(0, list(x))]), json!([placed(1, list(y))])];
    let opened = [json!([placed(0, list(""))]), json!([placed(1, list(""))])];
    for (first, later, want) in [
        (
            &empty_and_x[..],
            vec![json!([list("")])],
            [("inspect", &none), ("inspect", &of_x)],
        ),
        (
            &x_and_y[..],
            vec![json!([list("")])],
            [("inspect", &of_x), ("inspect", &of_y)],
        ),
        // Said again, one by one or together.
        (
            &x_and_y[..],
            vec![json!([list(y)]), json!([list(x)])],
            [("inspect", &of_x), ("inspect", &of_y)],
        ),
        (
            &[json!([list(x), list(y)])],
            vec![json!([list(x), list(y)])],
            [("inspect", &of_x), ("inspect", &of_y)],
        ),
        (
            &[json!([list(x), list(y)])],
            vec![json!([placed(1, list(y))]), json!([placed(0, list(x))])],
            [("inspect", &of_x), ("inspect", &of_y)],
        ),
        // The place goes on with its call, before the first call with that id.
        (
            &opened[..],
            vec![json!([list("")]), json!([placed(1, list(y))])],
            [("inspect", &none), ("inspect", &of_y)],
        ),
        (
            &[json!([placed(0, list(""))]), json!([other("")])],
            vec![
                json!([placed(0, rest("0", x))]),
                json!([placed(1, other(y))]),
            ],
            [("inspect", &of_x), ("other", &of_y)],
        ),
        (
            &[json!([list("")]), json!([other("")])],
            vec![
                json!([placed(0, rest("0", x))]),
                json!([placed(1, rest("0", y))]),
            ],
            [("inspect", &of_x), ("other", &of_y)],
        ),
        // Another tool, with a place on one of the two or on neither.
        (
            &[json!([list(x)])],
            vec![json!([placed(1, other(y))])],
            [("inspect", &of_x), ("other", &of_y)],
        ),
        (
            &[json!([list("")])],
            vec![json!([placed(1, other(y))])],
            [("inspect", &none), ("other", &of_y)],
        ),
        (
            &[json!([placed(1, list(x))])],
            vec![json!([other(y)])],
            [("inspect", &of_x), ("other", &of_y)],
        ),
        (
            &[json!([list(x)])],
            vec![json!([other(y)])],
            [("inspect", &of_x), ("other", &of_y)],
        ),
        // Without a name, a piece is of the call it comes after or under.
        (
            &[json!([list("")])],
            vec![json!([placed(1, other(""))]), json!([rest("0", y)])],
            [("inspect", &none), ("other", &of_y)],
        ),
        (
            &[json!([list(""), other("")])],
            vec![json!([rest("0", x), rest("0", y)])],
            [("inspect", &of_x), ("other", &of_y)],
        ),
    ] {
        let reply = deltas(&[first, &later[..]].concat());
        let (calls, message) = chat_turn(true, reply.clone()).await.expect(&reply);
        let ran: Vec<_> = calls
            .iter()
            .map(|call| (call.name.as_str(), &call.arguments))
            .collect();
        assert_eq!(ran, want, "{reply}");
        // Each goes back with an id of its own.
        assert_ne!(calls[0].id, calls[1].id, "{reply}");
        for (call, back) in calls.iter().zip(message["tool_calls"].as_array().unwrap()) {
            assert_eq!(back["id"], json!(call.id), "{reply}");
        }
    }
    // A piece that could be of either, or a call of its own: none runs.
    let half = "{\"path\":";
    let tool =
        |name: &str, arguments: &str| json!({"function":{"name":name,"arguments":arguments}});
    let two_open = [json!([placed(0, one.clone())]), json!([two])];
    for (first, later) in [
        (&empty_and_x[..], list(x)),
        // Without an id the same arguments can also be a repeat of another call.
        (&[json!([list(x)]), json!([other("")])], bare(x)),
        (&[json!([list("")]), json!([other(y)])], bare(y)),
        (
            &[
                json!([placed(0, one.clone())]),
                json!([piece("two", "other", y)]),
            ],
            bare(y),
        ),
        // The repeat can be the first piece to give the call a place.
        (
            &[
                json!([placed(0, list(""))]),
                json!([other("")]),
                json!([rest("0", x)]),
            ],
            placed(1, bare(x)),
        ),
        // An id cannot move a place already bound to another call.
        (&two_open[..], placed(0, rest("two", y))),
        (&empty_and_x[..], list(y)),
        (&x_and_y[..], list("{\"path\":\"/z\"}")),
        (&x_and_y[..], list(half)),
        (&[json!([list(""), other("")])], rest("0", y)),
        (&[json!([list("")])], placed(0, other(y))),
        // The arguments of a call that is over, after another opened empty.
        (
            &[json!([placed(1, other(y))]), json!([list("")])],
            rest("0", y),
        ),
        // Or again those of the call it comes after, with another still empty.
        (
            &[
                json!([placed(0, list(""))]),
                json!([other("")]),
                json!([placed(1, bare(y))]),
            ],
            rest("0", y),
        ),
        // The first was taken for the second, which would run before it.
        (
            &[json!([list("")]), json!([placed(1, list(y))])],
            placed(0, list(x)),
        ),
        // The place of a call without an id, with the id and the name of another.
        (
            &[
                json!([placed(0, tool("last", ""))]),
                json!([piece("two", "other", y)]),
            ],
            placed(0, piece("two", "other", "")),
        ),
        // The same without the name, and with an id that no call has.
        (
            &[
                json!([placed(0, tool("last", ""))]),
                json!([piece("two", "other", y)]),
            ],
            placed(0, rest("two", "")),
        ),
        (
            &[
                json!([placed(0, tool("last", ""))]),
                json!([piece("two", "other", y)]),
            ],
            placed(0, piece("three", "other", y)),
        ),
        // A tool of another call, or of none, for one that has an id.
        (&two_open[..], tool("inspect", x)),
        (&two_open[..], tool("last", "")),
    ] {
        let reply = deltas(&[first, &[json!([later])]].concat());
        let error = chat_turn(true, reply.clone()).await.expect_err(&reply);
        assert!(error.contains("none was run"), "{reply}: {error}");
    }

    // One id again in another piece of the stream goes on with its call.
    let later = deltas(&[
        json!([piece("0", "inspect", x)]),
        json!([piece("0", "inspect", y)]),
    ]);
    let error = chat_turn(true, later).await.unwrap_err();
    assert!(error.contains("not run"), "{error}");

    // One call or two: nothing says which, so none runs.
    for sent in [
        vec![json!([piece("one", "inspect", x)]), json!([twin])],
        vec![json!([one]), json!([twin])],
        vec![json!([one]), json!([piece("two", "inspect", x)])],
        vec![json!([one, two]), json!([bare(y)])],
    ] {
        let reply = deltas(&sent);
        let error = chat_turn(true, reply.clone()).await.expect_err(&reply);
        assert!(error.contains("none was run"), "{reply}: {error}");
    }
}

/// What a tool did is lost when the next request is refused for its weight.
#[tokio::test]
async fn an_answer_too_heavy_to_go_back_runs_nothing() {
    // A line of a stream can hold no more than a mebibyte here.
    let call = |at: usize| json!({"index":at,"id":format!("call-{at}"),"type":"function","signature":"s".repeat(500_000),"function":{"name":"inspect","arguments":"{}"}});
    let reply = |streamed: bool, count: usize| {
        let calls: Vec<Value> = (0..count).map(call).collect();
        if streamed {
            return deltas(&calls.iter().map(|call| json!([call])).collect::<Vec<_>>());
        }
        json!({"choices":[{"message":{"tool_calls":calls},"finish_reason":"tool_calls"}]})
            .to_string()
    };
    for streamed in [false, true] {
        // Alone, and with the answer before it.
        let (calls, first) = chat_turn(streamed, reply(streamed, 18)).await.unwrap();
        assert_eq!(calls.len(), 18);
        let error = chat_turn(streamed, reply(streamed, 34)).await;
        assert!(error.expect_err("alone").contains("were not run"));

        let mut req = request("custom", "m");
        req.api_key = Some("fixture-key".into());
        let (base, server) =
            one_shot_server("200 OK", "application/json", reply(streamed, 18)).await;
        req.base_url = base;
        let message = |role: &str| -> crate::ai::ChatMessage {
            serde_json::from_value(json!({"role":role,"content":"done"})).unwrap()
        };
        let mut before = message("assistant");
        before.native_turn = capture(&req, first);
        req.messages.push(before);
        req.messages.extend(calls.into_iter().map(|call| {
            let mut result = message("tool");
            result.tool_call_id = Some(call.id);
            result
        }));
        let error = if streamed {
            let sink = Sink::default();
            let ended = crate::ai_stream::ai_chat_stream_with_sink(&sink, req, "heavy").await;
            let sent = sink.0.lock().unwrap();
            assert!(sent.iter().all(|chunk| chunk.tool_calls.is_none()));
            ended.unwrap_err()
        } else {
            crate::ai::call_ai(req).await.unwrap_err().to_string()
        };
        server.await.unwrap();
        assert!(error.contains("were not run"), "{error}");
    }
}

/// An older Claude keeps its turn beside its calls. Over the limit the turn was
/// dropped and the calls ran, though their results could not follow it.
#[tokio::test]
async fn an_older_claude_too_heavy_to_go_back_runs_nothing() {
    // A line of a stream can hold no more than a mebibyte here.
    let event = |event: Value| format!("data: {event}\n\n");
    let start = |index: u64, block: Value| {
        event(json!({"type":"content_block_start","index":index,"content_block":block}))
    };
    let stop = |index: u64| event(json!({"type":"content_block_stop","index":index}));
    let piece = event(json!({"type":"content_block_delta","index":0,
        "delta":{"type":"thinking_delta","thinking":"s".repeat(500_000)}}));
    let call = json!({"type":"tool_use","id":"one","name":"inspect","input":{"path":"/x"}});
    let answer = json!({"type":"text","text":"done"});
    // The last event can be missing: the calls are then read at the end.
    for (pieces, block, reason, stopped, runs) in [
        (34, &call, "tool_use", true, false),
        (34, &call, "tool_use", false, false),
        (30, &call, "tool_use", true, true),
        (30, &call, "tool_use", false, true),
        (34, &answer, "end_turn", true, true),
        (34, &answer, "end_turn", false, true),
    ] {
        let reply = start(
            0,
            json!({"type":"thinking","thinking":"","signature":"signed"}),
        ) + &piece.repeat(pieces)
            + &stop(0)
            + &start(1, block.clone())
            + &stop(1)
            + &event(json!({"type":"message_delta","delta":{"stop_reason":reason}}))
            + &event(json!({"type":"message_stop"})).repeat(usize::from(stopped));
        let mut req = request("anthropic", "claude-haiku-4-5");
        assert!(!modern_anthropic(&req), "setup: read by the older reader");
        req.api_key = Some("fixture-key".into());
        let (base, server) = one_shot_server("200 OK", "text/event-stream", reply).await;
        req.base_url = base;
        let sink = Sink::default();
        let ended = crate::ai_stream::ai_chat_stream_with_sink(&sink, req, "heavy-claude").await;
        server.await.unwrap();
        let sent = sink.0.lock().unwrap();
        let last = sent.last().unwrap();
        let calls = sent.iter().filter(|chunk| chunk.tool_calls.is_some());
        let what = format!("{pieces} pieces, {reason}, stopped: {stopped}");
        assert_eq!(
            calls.count(),
            usize::from(runs && reason == "tool_use"),
            "{what}"
        );
        if runs {
            assert_eq!(ended, Ok(()), "{what}");
            assert_eq!(
                last.native_turn.is_some(),
                stopped && reason == "tool_use",
                "{what}"
            );
        } else {
            let error = ended.expect_err(&what);
            assert!(error.contains("were not run"), "{what}: {error}");
            assert!(last.done && last.content.contains("were not run"), "{what}");
        }
    }
}

/// The last answer of a turn calls nothing, so it does not go back: it was
/// refused for calls it did not have.
#[tokio::test]
async fn a_heavy_answer_without_calls_is_still_given() {
    let long = "s".repeat(500_000);
    let message = json!({"role":"assistant","content":"ok","reasoning_content":long.repeat(18)});
    let whole = json!({"choices":[{"message":message,"finish_reason":"stop"}]}).to_string();
    // A line of a stream can hold no more than a mebibyte here.
    let piece = |delta: Value, reason: Value| {
        let event = json!({"choices":[{"delta":delta,"finish_reason":reason}]});
        format!("data: {event}\n\n")
    };
    let mut stream = piece(json!({"role":"assistant","content":"ok"}), Value::Null);
    stream += &piece(json!({"reasoning_content":long}), Value::Null).repeat(18);
    stream += &(piece(json!({}), json!("stop")) + "data: [DONE]\n\n");
    for (streamed, reply) in [(false, whole), (true, stream)] {
        let mut req = request("kimi", "kimi-k3");
        assert!(modern_chat(&req), "setup: its answers carry a turn");
        req.api_key = Some("fixture-key".into());
        let (base, server) = one_shot_server("200 OK", "application/json", reply).await;
        req.base_url = base;
        // The turn before it called a tool, and fits with it only alone.
        let said = |role: &str| -> crate::ai::ChatMessage {
            serde_json::from_value(json!({"role":role,"content":"done"})).unwrap()
        };
        let (mut before, mut result) = (said("assistant"), said("tool"));
        let turn = json!({"role":"assistant","content":"","reasoning_content":long.repeat(18),
            "tool_calls":[{"id":"c","type":"function","function":{"name":"inspect","arguments":"{}"}}]});
        before.native_turn = capture(&req, turn);
        result.tool_call_id = Some("c".into());
        req.messages.extend([before, result]);
        let said = if streamed {
            let sink = Sink::default();
            let ended = crate::ai_stream::ai_chat_stream_with_sink(&sink, req, "heavy-text").await;
            assert_eq!(ended, Ok(()));
            let sent = sink.0.lock().unwrap();
            assert!(sent.last().unwrap().native_turn.is_some(), "setup: heavy");
            sent.iter().map(|chunk| chunk.content.clone()).collect()
        } else {
            let answer = crate::ai::call_ai(req).await.unwrap();
            assert!(answer.native_turn.is_some(), "setup: heavy");
            answer.content
        };
        server.await.unwrap();
        assert_eq!(said, "ok", "streamed: {streamed}");
    }
}

/// Without an id, or in the same place by its index, a second call cannot have a
/// place of its own: it is not run with the arguments of the first.
#[tokio::test]
async fn a_call_that_changes_its_tool_is_not_run() {
    let stream = |calls: &[Value]| {
        let pieces = calls.iter().map(|call| {
            let piece = json!({"choices":[{"delta":{"tool_calls":[call]}}]});
            format!("data: {piece}\n\n")
        });
        pieces.collect::<String>() + "data: [DONE]\n\n"
    };
    let first = json!({"function":{"name":"inspect","arguments":"{\"path\":\"/x\"}"}});
    for second in [
        json!({"function":{"name":"other","arguments":""}}),
        json!({"function":{"name":"other"}}),
        json!({"index":0,"id":"two","function":{"name":"other","arguments":"{}"}}),
    ] {
        let reply = stream(&[first.clone(), second]);
        let error = chat_turn(true, reply.clone()).await.expect_err(&reply);
        assert!(
            error.contains("inspect") && error.contains("other"),
            "{error}"
        );
    }
    // The name can change before the arguments, come late, or again.
    let early = json!({"function":{"name":"insp","arguments":""}});
    let late = json!({"function":{"arguments":"{\"path\":"}});
    let named = json!({"function":{"name":"inspect","arguments":"\"/x\"}"}});
    let again = json!({"function":{"name":"inspect","arguments":""}});
    for pieces in [vec![early, first], vec![late, named, again]] {
        let (calls, _) = chat_turn(true, stream(&pieces)).await.unwrap();
        assert_eq!((calls.len(), calls[0].name.as_str()), (1, "inspect"));
        assert_eq!(calls[0].arguments, json!({"path":"/x"}));
    }
}
