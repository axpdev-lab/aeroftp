// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

//! Ollama's `/api/chat`, for whole and streamed replies alike. Its
//! OpenAI-compatible endpoint cannot say how large the context has to be.
use crate::ai::{AIError, AIRequest, AIResponse};
use reqwest::{Client, Response, StatusCode};
use serde_json::{json, Value};

/// What Ollama loads a model with on most computers when nobody asks.
const DEFAULT_WINDOW: u64 = 4096;

/// What the server says about the context of one model.
#[derive(Clone, Copy, Default)]
struct Window {
    /// The most the model was made for.
    model: Option<u64>,
    /// `num_ctx` in its Modelfile.
    chosen: Option<u64>,
    /// What it is loaded with now.
    loaded: Option<u64>,
}

/// The context to ask for. The instructions and the tools of the agent fill
/// the default window by themselves, and Ollama cuts what does not fit without
/// saying so. What the user chose or the model already has is used as it is when
/// it is enough; otherwise the window doubles, because every new size loads the
/// model again.
fn context_window(
    body: &Value,
    max_tokens: Option<u32>,
    window: Window,
) -> Result<Option<u64>, AIError> {
    let mut size = body.get("tools").map_or(0, |tools| tools.to_string().len());
    for message in body["messages"].as_array().into_iter().flatten() {
        for text in [&message["content"], &message["thinking"]] {
            size += text.as_str().map_or(0, str::len);
        }
        size += message
            .get("tool_calls")
            .map_or(0, |calls| calls.to_string().len());
        size += message["images"].as_array().map_or(0, Vec::len) * 3 * 1024;
    }
    let size = size as u64;
    let most = window.model.unwrap_or(u64::MAX);
    // Text can pass four bytes a token. Refused only when it surely cannot fit.
    if size / 6 >= most {
        return Err(AIError::Api(format!(
            "This conversation is too long for the model: at least {} tokens, and it can hold {most}. Start a new chat or choose a model with a larger context.",
            size / 6
        )));
    }
    // Three bytes a token to be on the safe side, and room for the whole reply.
    let needed = size / 3 + u64::from(max_tokens.unwrap_or(2048));
    let have = window.chosen.max(window.loaded);
    let asked = match have {
        Some(have) if needed <= have => have,
        None if needed <= DEFAULT_WINDOW => return Ok(None),
        _ => needed.next_power_of_two(),
    };
    Ok(Some(asked.min(most)))
}

/// Empty where the server does not answer: the request itself will say why.
async fn window_of(client: &Client, request: &AIRequest) -> Window {
    let base = request.base_url.trim_end_matches('/');
    let ask = |call: reqwest::RequestBuilder| async {
        let call = with_key(call, request).timeout(std::time::Duration::from_secs(5));
        let response = call.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        crate::ai::read_response_json_bounded::<Value>(response, crate::ai::MAX_JSON_BODY_BYTES)
            .await
            .ok()
    };
    let show = client
        .post(format!("{base}/api/show"))
        .json(&json!({"model": request.model}));
    let (show, running) = tokio::join!(ask(show), ask(client.get(format!("{base}/api/ps"))));
    read_window(
        &request.model,
        &show.unwrap_or_default(),
        &running.unwrap_or_default(),
    )
}

fn read_window(model: &str, show: &Value, running: &Value) -> Window {
    let info = &show["model_info"];
    let family = info["general.architecture"].as_str().unwrap_or_default();
    let parameter = |line: &str| line.strip_prefix("num_ctx")?.trim().parse().ok();
    let tagged = format!("{model}:latest");
    Window {
        model: info[format!("{family}.context_length")].as_u64(),
        chosen: show["parameters"]
            .as_str()
            .and_then(|text| text.lines().find_map(parameter)),
        loaded: running["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["name"] == model || m["name"] == tagged.as_str())
            .and_then(|m| m["context_length"].as_u64()),
    }
}

/// For a server behind a proxy that wants a key; a local one ignores it.
fn with_key(call: reqwest::RequestBuilder, request: &AIRequest) -> reqwest::RequestBuilder {
    match request.api_key.as_deref().filter(|key| !key.is_empty()) {
        Some(key) => call.bearer_auth(key),
        None => call,
    }
}

/// The answer, and whether the model refused the tools it was offered.
pub(crate) async fn send(
    client: &Client,
    request: &AIRequest,
    stream: bool,
) -> Result<(Response, bool), AIError> {
    let mut options = json!({
        "num_predict": request.max_tokens,
        "temperature": request.temperature,
    });
    if let Some(top_p) = request.top_p {
        options["top_p"] = json!(top_p);
    }
    if let Some(top_k) = request.top_k {
        options["top_k"] = json!(top_k);
    }
    let mut body = json!({
        "model": request.model,
        "messages": crate::ai_native::ollama_messages(request)?,
        "stream": stream,
    });
    if let Some(tools) = request.tools.as_ref().filter(|tools| !tools.is_empty()) {
        body["tools"] = tools
            .iter()
            .map(|tool| json!({"type": "function", "function": tool}))
            .collect();
    }
    let window = window_of(client, request).await;
    if let Some(window) = context_window(&body, request.max_tokens, window)? {
        options["num_ctx"] = json!(window);
    }
    body["options"] = options;

    let url = format!("{}/api/chat", request.base_url.trim_end_matches('/'));
    let mut refused = false;
    loop {
        let response = with_key(client.post(&url), request)
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok((response, refused));
        }
        let error =
            crate::ai::read_response_text_bounded(response, crate::ai::MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_else(|e| e.to_string());
        // A model without tools can still chat: ask once more without them.
        if status == StatusCode::BAD_REQUEST
            && error.contains("does not support tools")
            && body
                .as_object_mut()
                .and_then(|body| body.remove("tools"))
                .is_some()
        {
            refused = true;
            continue;
        }
        return Err(AIError::Api(format!(
            "HTTP {}: {}",
            status,
            crate::ai::provider_error_text(&error, request.api_key.as_deref(), 500)
        )));
    }
}

/// The whole reply at once.
pub(crate) async fn call(client: &Client, request: &AIRequest) -> Result<AIResponse, AIError> {
    let response = send(client, request, false).await?.0;
    let reply: Value =
        crate::ai::read_response_json_bounded(response, crate::ai::MAX_JSON_BODY_BYTES).await?;
    let message = reply
        .get("message")
        .ok_or_else(|| AIError::InvalidResponse("Ollama reply without a message".into()))?;
    let mut turn = crate::ai_native::OllamaTurn::default();
    turn.add(message);
    let (tool_calls, native_turn) = turn.finish(request);
    let count = |field: &str| reply[field].as_u64().map(|n| n as u32);
    let (input, output) = (count("prompt_eval_count"), count("eval_count"));
    Ok(AIResponse {
        native_turn,
        content: message["content"].as_str().unwrap_or_default().to_owned(),
        model: request.model.clone(),
        tokens_used: input.zip(output).map(|(i, o)| i.saturating_add(o)),
        input_tokens: input,
        output_tokens: output,
        finish_reason: reply["done_reason"].as_str().map(str::to_owned),
        tool_calls,
        cache_creation_input_tokens: None,
        cache_read_input_tokens: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(text: usize, tools: usize) -> Value {
        json!({"messages":[{"role":"user","content":"x".repeat(text)}],
            "tools":[{"d":"y".repeat(tools)}]})
    }

    #[test]
    fn the_window_fits_the_request_and_its_reply() {
        let ask = |body: &Value, max| context_window(body, Some(max), Window::default()).unwrap();
        // A short chat with a short reply leaves the choice to the server.
        assert_eq!(ask(&body(300, 0), 2048), None);
        assert_eq!(ask(&body(300, 0), 4096), Some(8192));
        // The agent's instructions and tools, as measured: about 15 KB.
        let agent = body(3_000, 12_000);
        assert_eq!(ask(&agent, 2048), Some(8192));
        assert_eq!(ask(&agent, 4096), Some(16_384));
        // The whole limit the user chose, or the reply is cut before it.
        assert_eq!(ask(&agent, 30_000), Some(65_536));
        // The reasoning that goes back takes its room too.
        let thought = json!({"messages":[{"content":"","thinking":"x".repeat(30_000)}]});
        assert_eq!(ask(&thought, 2048), Some(16_384));
        // An image weighs what the model sees, not its base64.
        let image = json!({"messages":[{"content":"q","images":["z".repeat(3_000_000)]}]});
        assert_eq!(ask(&image, 2048), None);
    }

    #[test]
    fn a_window_that_is_enough_is_kept_as_it_is() {
        let ask = |text, window| context_window(&body(text, 0), Some(2048), window).unwrap();
        let none = Window::default();
        for enough in [64_000, 12_000, 8192] {
            let chosen = Window {
                chosen: Some(enough),
                ..none
            };
            let loaded = Window {
                loaded: Some(enough),
                ..none
            };
            assert_eq!(ask(15_000, chosen), Some(enough));
            assert_eq!(ask(15_000, loaded), Some(enough));
        }
        // Not enough: doubled, also from a small one of the user.
        let small = Window {
            chosen: Some(2048),
            loaded: Some(4096),
            ..none
        };
        assert_eq!(ask(15_000, small), Some(8192));
        assert_eq!(
            ask(
                3_000,
                Window {
                    chosen: Some(2048),
                    ..none
                }
            ),
            Some(4096)
        );
    }

    #[test]
    fn the_model_sets_the_limit_and_only_a_sure_excess_is_refused() {
        let small = Window {
            model: Some(6_000),
            ..Window::default()
        };
        let ask = |text| context_window(&body(text, 0), None, small);
        assert_eq!(ask(15_000).unwrap(), Some(6_000));
        let long = context_window(&body(300, 0), Some(1_000_000), small);
        assert_eq!(long.unwrap(), Some(6_000));
        // It may still fit: the server gets it.
        assert_eq!(ask(30_000).unwrap(), Some(6_000));
        let error = ask(60_000).unwrap_err().to_string();
        assert!(
            error.contains("too long") && error.contains("6000"),
            "{error}"
        );
    }

    #[test]
    fn the_server_says_what_the_model_holds() {
        let show = json!({"parameters":"temperature                    1\nnum_ctx                        16384",
            "model_info":{"general.architecture":"gemma4","gemma4.context_length":262144}});
        let running = json!({"models":[{"name":"other:7b","context_length":1},{"name":"m:latest","context_length":8192}]});
        let window = read_window("m", &show, &running);
        assert_eq!(
            (window.model, window.chosen, window.loaded),
            (Some(262_144), Some(16_384), Some(8192))
        );
        let silent = read_window("m", &Value::Null, &Value::Null);
        assert!(silent.model.or(silent.chosen).or(silent.loaded).is_none());
    }

    #[tokio::test]
    async fn window_probes_do_not_read_bodies_of_failed_responses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let header_end = loop {
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                    let mut part = [0u8; 4096];
                    let read = socket.read(&mut part).await.unwrap_or(0);
                    assert!(read > 0, "client sent probe headers");
                    raw.extend_from_slice(&part[..read]);
                };
                let head = String::from_utf8_lossy(&raw[..header_end]).to_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0);
                let mut body_received = raw.len() - header_end;
                while body_received < length {
                    let mut part = [0u8; 4096];
                    let read = socket.read(&mut part).await.unwrap_or(0);
                    assert!(read > 0, "client finished probe body");
                    body_received += read;
                }
                // 8 MiB declared, well under the 32 MiB JSON cap: a reader that
                // ignored status would block on the missing body until timeout.
                let head = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 8388608\r\nConnection: close\r\n\r\n";
                socket.write_all(head.as_bytes()).await.unwrap();
                let close = async {
                    let mut part = [0u8; 256];
                    while matches!(socket.read(&mut part).await, Ok(n) if n > 0) {}
                };
                tokio::time::timeout(std::time::Duration::from_secs(3), close)
                    .await
                    .expect("client closed probe socket without waiting for the 8 MiB body");
            }
        });

        let client = Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{address}");
        let window = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            window_of(&client, &request(url)),
        )
        .await
        .expect("window_of returned from headers without reading error bodies");
        assert!(window.model.is_none() && window.chosen.is_none() && window.loaded.is_none());
        tokio::time::timeout(std::time::Duration::from_secs(6), server)
            .await
            .expect("probe server finished before outer join deadline")
            .unwrap();
    }

    #[derive(Default)]
    struct Sink(
        std::sync::Mutex<Vec<crate::ai_stream::StreamChunk>>,
        std::sync::Mutex<Vec<String>>,
    );
    impl crate::ai_core::EventSink for Sink {
        fn emit_stream_chunk(&self, _: &str, chunk: &crate::ai_stream::StreamChunk) {
            self.0.lock().unwrap().push(chunk.clone());
        }
        fn emit_tool_progress(&self, _: &crate::ai_core::ToolProgress) {}
        fn emit_app_control(&self, name: &str, _: &Value) {
            self.1.lock().unwrap().push(name.to_string());
        }
    }

    /// A server that knows one model and gives `replies` to `/api/chat`, in
    /// order. Resolves to the chat requests it got.
    async fn ollama(
        replies: Vec<(&'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut sent = Vec::new();
            let mut replies = replies.into_iter();
            while replies.len() > 0 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let (head, body) = loop {
                    let mut buffer = [0; 4096];
                    let read = socket.read(&mut buffer).await.unwrap();
                    assert!(read > 0, "request closed early");
                    raw.extend_from_slice(&buffer[..read]);
                    let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&raw[..end]).to_string();
                    if head.starts_with("GET") {
                        break (head, Value::Null);
                    }
                    if let Ok(body) = serde_json::from_slice(&raw[end + 4..]) {
                        break (head, body);
                    }
                };
                let (status, reply) = if head.contains("/api/chat") {
                    sent.push(body);
                    replies.next().unwrap()
                } else if head.contains("/api/show") {
                    ("200 OK", json!({"parameters":"num_ctx 16384"}).to_string())
                } else {
                    ("200 OK", json!({"models":[]}).to_string())
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            sent
        });
        (address, server)
    }

    fn request(base_url: String) -> AIRequest {
        serde_json::from_value(
            json!({"provider_type":"ollama","model":"m","base_url":base_url,
            "messages":[{"role":"user","content":"q"}],
            "tools":[{"name":"inspect","description":"d","parameters":{"type":"object"}}],
            "turn_scope":"turn"}),
        )
        .unwrap()
    }

    /// What is sent once the calls of `turn` have their results, in any order.
    fn next_messages(
        turn: Option<crate::ai_native::NativeTurn>,
        calls: &[crate::ai::AIToolCall],
        base_url: &str,
    ) -> Vec<Value> {
        let echo: Vec<_> = calls
            .iter()
            .map(|c| json!({"id":c.id,"name":c.name,"arguments":c.arguments.to_string()}))
            .collect();
        let mut messages = vec![json!({"role":"assistant","content":"","native_turn":turn,
            "tool_calls_echo":echo})];
        messages.extend(calls.iter().rev().map(
            |c| json!({"role":"tool","tool_call_id":c.id,"content":format!("result of {}", c.id)}),
        ));
        let mut next = request(base_url.to_string());
        next.messages.extend(
            messages
                .into_iter()
                .map(|m| serde_json::from_value(m).unwrap()),
        );
        crate::ai_native::validate_history(&next).unwrap();
        crate::ai_native::ollama_messages(&next)
            .unwrap()
            .split_off(1)
    }

    const NO_TOOLS: &str =
        r#"{"error":"registry.ollama.ai/library/m:latest does not support tools"}"#;

    #[tokio::test]
    async fn a_streamed_reply_offers_the_tools_and_reads_the_calls() {
        let call = json!({"message":{"content":"","tool_calls":[{"function":{"index":0,"name":"inspect",
            "arguments":{"path":"/x"}}}]},"done":false});
        let thought = json!({"message":{"content":"","thinking":"hm"},"done":false});
        let more = json!({"message":{"content":"Both.","thinking":", yes","tool_calls":[
            {"id":"own","function":{"name":"inspect"}}]},"done":false});
        let end = json!({"message":{"content":""},"done":true});
        let reply = format!("{thought}\n{call}\n{more}\n{end}\n");
        let (url, server) = ollama(vec![("200 OK", reply)]).await;
        let sink = Sink::default();
        crate::ai_stream::ai_chat_stream_with_sink(&sink, request(url.clone()), "ollama-tools")
            .await
            .unwrap();
        let sent = server.await.unwrap();
        assert_eq!(sent[0]["tools"][0]["type"], "function");
        assert_eq!(sent[0]["tools"][0]["function"]["name"], "inspect");
        // The Modelfile's choice, which a smaller request must not lower.
        assert_eq!(sent[0]["options"]["num_ctx"], 16_384);
        let chunks = sink.0.into_inner().unwrap();
        let thinking: Vec<_> = chunks.iter().map(|c| c.thinking.as_deref()).collect();
        assert_eq!(thinking, [Some("hm"), None, Some(", yes"), None]);
        assert!(sink.1.into_inner().unwrap().is_empty());
        let calls = chunks.iter().find_map(|c| c.tool_calls.clone()).unwrap();
        assert_eq!(calls[0].name, "inspect");
        assert_eq!(calls[0].arguments, json!({"path":"/x"}));
        assert!(!calls[0].id.is_empty());
        // The calls go back whole, with the reasoning and every result.
        let turn = chunks.iter().find_map(|c| c.native_turn.clone());
        assert_eq!(
            next_messages(turn, &calls, &url),
            [
                json!({"role":"assistant","content":"Both.","thinking":"hm, yes","tool_calls":[
                    {"id":calls[0].id,"function":{"index":0,"name":"inspect","arguments":{"path":"/x"}}},
                    {"id":"own","function":{"name":"inspect","arguments":{}}}]}),
                json!({"role":"tool","tool_name":"inspect",
                    "content":format!("result of {}", calls[0].id)}),
                json!({"role":"tool","tool_name":"inspect","content":"result of own"}),
            ]
        );
    }

    #[tokio::test]
    async fn a_model_without_tools_is_asked_again_without_them() {
        let text = json!({"message":{"content":"hi"},"done":true});
        let (url, server) = ollama(vec![
            ("400 Bad Request", NO_TOOLS.into()),
            ("200 OK", format!("{text}\n")),
        ])
        .await;
        let sink = Sink::default();
        crate::ai_stream::ai_chat_stream_with_sink(&sink, request(url), "ollama-plain")
            .await
            .unwrap();
        let sent = server.await.unwrap();
        assert!(sent[0].get("tools").is_some() && sent[1].get("tools").is_none());
        assert_eq!(sink.0.into_inner().unwrap()[0].content, "hi");
        // Whoever asked for tools learns that there were none.
        assert_eq!(
            sink.1.into_inner().unwrap(),
            [crate::ai_stream::TOOLS_REFUSED]
        );
    }

    /// The desktop chat asks for whole replies after the first tool.
    #[tokio::test]
    async fn a_whole_reply_takes_the_same_road() {
        let reply = json!({"message":{"content":"ok","thinking":"hm","tool_calls":[{"id":"a","function":{"name":"inspect","arguments":{}}}]},
            "done":true,"done_reason":"stop","prompt_eval_count":7,"eval_count":2});
        let (url, server) = ollama(vec![("200 OK", reply.to_string())]).await;
        let answer = crate::ai::call_ai(request(format!("{url}/")))
            .await
            .unwrap();
        let sent = server.await.unwrap();
        assert_eq!(
            (&sent[0]["stream"], &sent[0]["options"]["num_ctx"]),
            (&json!(false), &json!(16_384))
        );
        assert_eq!(
            (answer.content.as_str(), answer.tokens_used),
            ("ok", Some(9))
        );
        let calls = answer.tool_calls.unwrap();
        assert_eq!(calls[0].id, "a");
        let next = next_messages(answer.native_turn, &calls, &url);
        assert_eq!(
            (&next[0]["content"], &next[0]["thinking"]),
            (&json!("ok"), &json!("hm"))
        );
        assert_eq!(next[1]["content"], "result of a");
    }
}
