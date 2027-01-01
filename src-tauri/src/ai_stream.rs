// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

// AI Streaming Module for AeroFTP
// SSE/chunked streaming for OpenAI, Anthropic, Gemini, Ollama

use futures_util::StreamExt;
use reqwest::Client;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tauri::AppHandle;

use crate::ai::{provider_error_text, AIProviderType, AIRequest, AIToolCall, AI_STREAM_CLIENT};
use crate::ai_core::EventSink;

/// Registry of active streams that can be cancelled by stream_id.
static ACTIVE_STREAMS: LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// Async transport may be dropped before returning (runner cancellation/abort).
// Keep registry cleanup synchronous and tied to the future's lifetime.
struct StreamRegistration<'a> {
    id: &'a str,
    cancel: Arc<AtomicBool>,
}

impl Drop for StreamRegistration<'_> {
    fn drop(&mut self) {
        let mut streams = ACTIVE_STREAMS.lock().unwrap_or_else(|e| e.into_inner());
        if streams
            .get(self.id)
            .is_some_and(|flag| Arc::ptr_eq(flag, &self.cancel))
        {
            streams.remove(self.id);
        }
    }
}

#[cfg(test)]
mod stream_registration_tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    struct Sink;
    impl EventSink for Sink {
        fn emit_stream_chunk(&self, _: &str, _: &StreamChunk) {}
        fn emit_tool_progress(&self, _: &crate::ai_core::ToolProgress) {}
        fn emit_app_control(&self, _: &str, _: &serde_json::Value) {}
    }

    #[tokio::test]
    async fn dropping_transport_while_waiting_for_headers_removes_registration() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let request: AIRequest = serde_json::from_value(serde_json::json!({
            "provider_type": "ollama", "model": "fixture", "messages": [],
            "base_url": format!("http://{address}")
        }))
        .unwrap();
        let id = format!("registration-test-{}", uuid::Uuid::new_v4());
        {
            let stream = ai_chat_stream_with_sink(&Sink, request, &id);
            tokio::pin!(stream);
            let connected = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut byte = [0];
                socket.read_exact(&mut byte).await.unwrap();
                socket
            };
            let _socket = tokio::select! {
                result = &mut stream => panic!("transport finished unexpectedly: {result:?}"),
                socket = tokio::time::timeout(std::time::Duration::from_secs(5), connected) => socket.unwrap(),
            };
            assert!(ACTIVE_STREAMS.lock().unwrap().contains_key(&id));
            // Leave the scope with the request still awaiting HTTP headers.
        }
        assert!(!ACTIVE_STREAMS.lock().unwrap().contains_key(&id));
    }

    #[test]
    fn old_registration_cannot_remove_a_replacement_with_the_same_id() {
        let id = format!("registration-test-{}", uuid::Uuid::new_v4());
        let old = Arc::new(AtomicBool::new(false));
        let replacement = Arc::new(AtomicBool::new(false));
        ACTIVE_STREAMS
            .lock()
            .unwrap()
            .insert(id.clone(), replacement.clone());
        drop(StreamRegistration {
            id: &id,
            cancel: old,
        });
        assert!(Arc::ptr_eq(
            ACTIVE_STREAMS.lock().unwrap().get(&id).unwrap(),
            &replacement
        ));
        drop(StreamRegistration {
            id: &id,
            cancel: replacement,
        });
        assert!(!ACTIVE_STREAMS.lock().unwrap().contains_key(&id));
    }
}

#[cfg(test)]
mod reply_end_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Default)]
    struct Chunks(Mutex<Vec<StreamChunk>>);
    impl EventSink for Chunks {
        fn emit_stream_chunk(&self, _: &str, chunk: &StreamChunk) {
            self.0.lock().unwrap().push(chunk.clone());
        }
        fn emit_tool_progress(&self, _: &crate::ai_core::ToolProgress) {}
        fn emit_app_control(&self, _: &str, _: &serde_json::Value) {}
    }

    /// A request to `model`, and the server that answers it with `body` and
    /// closes the connection.
    async fn asked(
        provider: &str,
        model: &str,
        body: &str,
    ) -> (AIRequest, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        );
        let server = tokio::spawn(async move {
            let mut socket = loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                // The whole request first: closing on unread bytes resets the connection.
                let mut request = Vec::new();
                let mut part = [0; 4096];
                let head = loop {
                    let read = socket.read(&mut part).await.unwrap();
                    request.extend_from_slice(&part[..read]);
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let Some((head, sent)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length: usize = head
                        .split_once("content-length: ")
                        .and_then(|(_, rest)| rest.lines().next()?.trim().parse().ok())
                        .unwrap_or(0);
                    if read == 0 || sent.len() >= length {
                        break head.to_string();
                    }
                };
                // Ollama is asked about its context window before the chat.
                if !head.contains("/api/ps") && !head.contains("/api/show") {
                    break socket;
                }
                let nothing = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                socket.write_all(nothing.as_bytes()).await.unwrap();
            };
            socket.write_all(answer.as_bytes()).await.unwrap();
            // The reader may have left already, when it refuses the reply.
            let _ = socket.shutdown().await;
        });
        let request: AIRequest = serde_json::from_value(serde_json::json!({
            "provider_type": provider, "model": model, "api_key": "fixture-key",
            "base_url": format!("http://{address}"),
            "messages": [{"role": "user", "content": "hello"}],
        }))
        .unwrap();
        (request, server)
    }

    /// The outcome and the chunks of a reply whose body is `body`, after which
    /// the server closes the connection.
    async fn reply(provider: &str, body: &str) -> (Result<(), String>, Vec<StreamChunk>) {
        reply_of(provider, "fixture", body).await
    }

    async fn reply_of(
        provider: &str,
        model: &str,
        body: &str,
    ) -> (Result<(), String>, Vec<StreamChunk>) {
        let (request, server) = asked(provider, model, body).await;
        let sink = Chunks::default();
        let id = format!("reply-end-test-{}", uuid::Uuid::new_v4());
        let result = ai_chat_stream_with_sink(&sink, request, &id).await;
        server.await.unwrap();
        (result, sink.0.into_inner().unwrap())
    }

    const CUT: &str = "The connection closed before the reply was complete";

    /// The text of a reply in each format, then what its provider ends it with.
    const FORMATS: [(&str, &str, &str); 8] = [
        (
            "custom",
            "data: {\"choices\":[{\"delta\":{\"content\":\"half\"},\"finish_reason\":null}]}\n",
            "data: [DONE]\n",
        ),
        // Without the last event some servers leave out, and without a last newline.
        (
            "custom",
            "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
        ),
        (
            "custom",
            "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n",
            "data: [DONE]",
        ),
        (
            "anthropic",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"half\"}}\n",
            "data: {\"type\":\"message_stop\"}\n",
        ),
        // The reason alone, and the same without a last newline.
        (
            "anthropic",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"half\"}}\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n",
        ),
        (
            "anthropic",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"half\"}}\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}",
        ),
        (
            "google",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"half\"}]}}]}\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n",
        ),
        (
            "ollama",
            "{\"message\":{\"content\":\"half\"},\"done\":false}\n",
            "{\"message\":{\"content\":\"\"},\"done\":true}\n",
        ),
    ];

    /// The chat showed a reply whose connection had closed half way as if it
    /// were whole, or an empty one, without a word.
    #[tokio::test]
    async fn a_reply_that_breaks_off_is_an_error_and_a_whole_one_is_not() {
        for (provider, text, end) in FORMATS {
            let (result, chunks) = reply(provider, text).await;
            assert_eq!(result, Err(CUT.to_string()), "{provider}: {text}");
            assert_eq!(chunks[0].content, "half", "{provider}");
            let last = chunks.last().unwrap();
            assert!(last.done, "{provider}");
            assert_eq!(last.content, format!("Error: {CUT}"), "{provider}");

            let (result, chunks) = reply(provider, &format!("{text}{end}")).await;
            assert_eq!(result, Ok(()), "{provider}: {end}");
            let said: String = chunks.iter().map(|chunk| chunk.content.as_str()).collect();
            assert_eq!(said, "half", "{provider}: {end}");
            // Without a last chunk the chat waits until its timeout.
            assert_eq!(
                chunks.iter().filter(|chunk| chunk.done).count(),
                1,
                "{provider}: {end}"
            );
        }
    }

    /// A call in the format of `provider`, its arguments as the server wrote
    /// them, and the end of a reply that asks for a tool.
    fn call(provider: &str, arguments: &str, end: &str) -> String {
        let events = if provider == "anthropic" {
            vec![
                serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "c", "name": "local_list", "input": {}}}),
                serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": arguments}}),
            ]
        } else {
            vec![
                serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c", "function": {"name": "local_list", "arguments": arguments}}]}}]}),
            ]
        };
        let events: String = events
            .iter()
            .map(|event| format!("data: {event}\n"))
            .collect();
        format!("{events}{end}")
    }

    /// Its arguments did not parse, and the call ran with none: a list or a
    /// delete of whatever the tool takes by itself.
    #[tokio::test]
    async fn a_tool_call_that_breaks_off_is_not_run() {
        let broken = "{\"path\": \"/a";
        let (result, chunks) = reply("custom", &call("custom", broken, "")).await;
        assert_eq!(result, Err(CUT.to_string()));
        assert!(chunks.iter().all(|chunk| chunk.tool_calls.is_none()));

        // The two ways each reader ends a reply: its last event, and the close.
        for (provider, end) in [
            ("custom", "data: [DONE]\n"),
            (
                "custom",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n",
            ),
            ("anthropic", "data: {\"type\":\"message_stop\"}\n"),
            (
                "anthropic",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n",
            ),
        ] {
            let (result, chunks) = reply(provider, &call(provider, broken, end)).await;
            let error = result.expect_err(end);
            assert!(
                error.contains("local_list") && error.contains("not run"),
                "{end}: {error}"
            );
            assert!(
                chunks.iter().all(|chunk| chunk.tool_calls.is_none()),
                "{end}"
            );
            assert_eq!(chunks.iter().filter(|chunk| chunk.done).count(), 1, "{end}");

            // Whole ones run, and a tool that takes nothing can say so in its way.
            for (arguments, want) in [
                ("{\"path\": \"/a\"}", serde_json::json!({"path": "/a"})),
                (
                    "\"{\\\"path\\\": \\\"/a\\\"}\"",
                    serde_json::json!({"path": "/a"}),
                ),
                ("", serde_json::json!({})),
                ("null", serde_json::json!({})),
            ] {
                let (result, chunks) = reply(provider, &call(provider, arguments, end)).await;
                // At the limit nothing tells it from a call cut after its name.
                let limit = end.contains("length") || end.contains("max_tokens");
                if limit && want == serde_json::json!({}) {
                    let error = result.expect_err(end);
                    assert!(error.contains("local_list"), "{end}: {error}");
                    assert!(chunks.iter().all(|chunk| chunk.tool_calls.is_none()));
                    continue;
                }
                assert_eq!(result, Ok(()), "{end}: {arguments}");
                let ran = chunks.iter().find_map(|chunk| chunk.tool_calls.as_ref());
                assert_eq!(ran.expect(end)[0].arguments, want, "{end}: {arguments}");
            }
        }
    }

    /// A reply cut at the limit just after the name of a tool ran it with its
    /// defaults. One that ended by itself can call a tool that takes nothing.
    #[tokio::test]
    async fn a_call_without_arguments_does_not_run_when_the_limit_cut_the_reply() {
        let call = |arguments: serde_json::Value| serde_json::json!([{"index": 0, "id": "c", "function": {"name": "local_list", "arguments": arguments}}]);
        let ends = [
            ("custom", "length", "stop"),
            ("custom", "model_length", "tool_calls"),
            ("anthropic", "max_tokens", "tool_use"),
            ("anthropic", "model_context_window_exceeded", "end_turn"),
            ("google", "MAX_TOKENS", "STOP"),
            ("ollama", "length", "stop"),
        ];
        for (provider, limit, own) in ends {
            for (reason, given, streamed) in [limit, own].into_iter().flat_map(|reason| {
                [(false, true), (false, false), (true, true), (true, false)]
                    .map(|(given, streamed)| (reason, given, streamed))
            }) {
                let arguments = if given {
                    serde_json::json!({"path": "/a"})
                } else {
                    serde_json::json!({})
                };
                let body = match (provider, streamed) {
                    ("custom", true) => {
                        let text = if given { arguments.to_string() } else { String::new() };
                        format!("data: {}\n", serde_json::json!({"choices": [{"delta": {"tool_calls": call(text.into())}, "finish_reason": reason}]}))
                    }
                    ("custom", false) => serde_json::json!({"choices": [{"message": {"tool_calls": call(arguments.clone())}, "finish_reason": reason}]}).to_string(),
                    ("anthropic", true) => [
                        serde_json::json!({"type": "content_block_start", "content_block": {"type": "tool_use", "id": "c", "name": "local_list", "input": arguments}}),
                        serde_json::json!({"type": "content_block_stop"}),
                        serde_json::json!({"type": "message_delta", "delta": {"stop_reason": reason}}),
                        serde_json::json!({"type": "message_stop"}),
                    ]
                    .map(|event| format!("data: {event}\n"))
                    .concat(),
                    ("anthropic", false) => serde_json::json!({"content": [{"type": "tool_use", "id": "c", "name": "local_list", "input": arguments}], "stop_reason": reason}).to_string(),
                    ("google", _) => {
                        let reply = serde_json::json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "local_list", "args": arguments}}]}, "finishReason": reason}]});
                        if streamed { format!("data: {reply}\n") } else { reply.to_string() }
                    }
                    _ => serde_json::json!({"message": {"content": "", "tool_calls": call(arguments.clone())}, "done": true, "done_reason": reason}).to_string() + "\n",
                };
                let case = format!("{provider}, streamed: {streamed}: {body}");
                let ran = if streamed {
                    let (result, chunks) = reply(provider, &body).await;
                    let calls = chunks.into_iter().find_map(|chunk| chunk.tool_calls);
                    assert_eq!(result.is_ok(), calls.is_some(), "{case}");
                    result.map(|()| calls.unwrap())
                } else {
                    let (request, server) = asked(provider, "fixture", &body).await;
                    let answer = crate::ai::call_ai(request).await;
                    server.abort();
                    answer
                        .map(|answer| answer.tool_calls.expect("the call"))
                        .map_err(|error| error.to_string())
                };
                if reason == limit && !given {
                    let error = ran.expect_err(&case);
                    assert!(
                        error.contains("local_list") && error.contains("token limit"),
                        "{case}: {error}"
                    );
                } else {
                    assert_eq!(ran.expect(&case)[0].arguments, arguments, "{case}");
                }
            }
        }
    }

    /// Stop reached only a reply already being written: before it, the user
    /// waited for the whole refusal, and for the second request after it.
    #[tokio::test]
    async fn a_stop_before_the_first_answer_ends_the_wait_and_asks_nothing_more() {
        // The two that can ask twice are stopped in the middle of the refusal.
        for (provider, refusal, begun) in [
            ("custom", "temperature is not supported", true),
            ("ollama", "does not support tools", true),
            ("anthropic", "no", false),
            ("google", "no", false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let request: AIRequest = serde_json::from_value(serde_json::json!({
                "provider_type": provider, "model": "fixture", "api_key": "fixture-key",
                "base_url": format!("http://{}", listener.local_addr().unwrap()),
                "messages": [{"role": "user", "content": "hello"}], "temperature": 0.3,
                "tools": [{"name": "t", "description": "d", "parameters": {"type": "object"}}],
            }))
            .unwrap();
            let sink = Chunks::default();
            let id = format!("stop-test-{}", uuid::Uuid::new_v4());
            let slow = async {
                // Ollama is asked about its context window before the chat.
                let mut chat = loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut part = [0; 4096];
                    let read = socket.read(&mut part).await.unwrap();
                    let head = String::from_utf8_lossy(&part[..read]).to_string();
                    if !head.contains("/api/ps") && !head.contains("/api/show") {
                        break socket;
                    }
                };
                let start = format!(
                    "HTTP/1.1 400 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    refusal.len()
                );
                let (before, after) = if begun {
                    (start, refusal.to_string())
                } else {
                    (String::new(), start + refusal)
                };
                chat.write_all(before.as_bytes()).await.unwrap();
                ai_cancel_stream(id.clone()).await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                let _ = chat.write_all(after.as_bytes()).await;
                let again = std::time::Duration::from_millis(200);
                tokio::time::timeout(again, listener.accept()).await.is_ok()
            };
            let (result, asked_again) =
                tokio::join!(ai_chat_stream_with_sink(&sink, request, &id), slow);
            assert_eq!(result, Ok(()), "{provider}");
            assert!(!asked_again, "{provider}");
            let chunks = sink.0.into_inner().unwrap();
            assert_eq!(chunks.len(), 1, "{provider}: {chunks:?}");
            assert!(chunks[0].done && chunks[0].content.is_empty(), "{provider}");
        }
    }

    /// The same for a reply that comes in one piece.
    #[tokio::test]
    async fn a_whole_reply_with_a_broken_call_does_not_run_it() {
        for (arguments, runs) in [("{\"path\": \"/a", false), ("{\"path\": \"/a\"}", true)] {
            let body = serde_json::json!({"choices": [{"message": {"content": null, "tool_calls": [
                {"id": "c", "type": "function", "function": {"name": "local_list", "arguments": arguments}}
            ]}, "finish_reason": "tool_calls"}]});
            let (request, server) = asked("custom", "fixture", &body.to_string()).await;
            let result = crate::ai::call_ai(request).await;
            server.await.unwrap();
            match result {
                Ok(reply) => {
                    assert!(runs, "{arguments}");
                    let calls = reply.tool_calls.expect("the call");
                    assert_eq!(calls[0].arguments, serde_json::json!({"path": "/a"}));
                }
                Err(error) => {
                    assert!(!runs, "{error}");
                    assert!(error.to_string().contains("local_list"), "{error}");
                }
            }
        }
    }

    #[test]
    fn a_reply_the_user_stopped_runs_no_tool() {
        let calls = [PartialToolCall {
            name: "local_list".into(),
            arguments: "{\"path\": \"/a".into(),
            ..Default::default()
        }];
        let stopped = finished_calls(&calls, false, &AtomicBool::new(true));
        assert!(stopped.expect("not an error").is_none());
        assert!(finished_calls(&calls, false, &AtomicBool::new(false)).is_err());
    }

    /// Stops its reply at the first text, with the rest of it already arrived.
    #[derive(Default)]
    struct Stopping(Chunks);
    impl EventSink for Stopping {
        fn emit_stream_chunk(&self, id: &str, chunk: &StreamChunk) {
            if let Some(cancel) = ACTIVE_STREAMS.lock().unwrap().get(id) {
                cancel.store(true, Ordering::Relaxed);
            }
            self.0.emit_stream_chunk(id, chunk);
        }
        fn emit_tool_progress(&self, _: &crate::ai_core::ToolProgress) {}
        fn emit_app_control(&self, _: &str, _: &serde_json::Value) {}
    }

    #[tokio::test]
    async fn a_call_that_cannot_be_read_is_no_error_after_a_stop() {
        let text = "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n";
        let odd = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"one\",\"function\":{\"name\":\"local_list\",\"arguments\":7}}]}}]}";
        for body in [
            format!("{text}{odd}\ndata: [DONE]\n"),
            format!("{text}{odd}"),
        ] {
            let (request, server) = asked("custom", "fixture", &body).await;
            let sink = Stopping::default();
            let id = format!("stopped-test-{}", uuid::Uuid::new_v4());
            let result = ai_chat_stream_with_sink(&sink, request, &id).await;
            server.await.unwrap();
            assert_eq!(result, Ok(()), "{body}");
            let chunks = sink.0 .0.into_inner().unwrap();
            let said: String = chunks.iter().map(|chunk| chunk.content.as_str()).collect();
            assert_eq!(said, "half", "{body}");
            assert!(chunks.iter().all(|chunk| chunk.tool_calls.is_none()));
            // Without the stop it is an error.
            assert!(reply("custom", &body).await.0.is_err(), "{body}");
        }
    }

    /// The error was sent as the text of a reply that had ended well, with the
    /// calls it had begun.
    #[tokio::test]
    async fn a_reply_too_long_to_read_is_an_error() {
        for (provider, text, _) in FORMATS {
            let body = format!("{text}{}", "x".repeat(MAX_BUFFER_SIZE + 1));
            let (result, chunks) = reply(provider, &body).await;
            let error = result.expect_err(provider);
            assert!(error.contains("exceeded 50MB limit"), "{provider}: {error}");
            let last = chunks.last().unwrap();
            assert_eq!(last.content, format!("Error: {error}"), "{provider}");
            assert_eq!(
                chunks.iter().filter(|chunk| chunk.done).count(),
                1,
                "{provider}"
            );
        }
    }

    /// The limit fell in a call and the connection closed before `message_stop`:
    /// the error said only that the reply was not complete.
    #[tokio::test]
    async fn a_call_cut_by_the_limit_says_so_without_the_last_event() {
        let end = |reason: &str| {
            format!(
                "data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{reason}\"}}}}\n"
            )
        };
        let cut = call("anthropic", "{\"path\": \"/a", &end("max_tokens"));
        let (result, chunks) = reply_of("anthropic", "claude-opus-5-5", &cut).await;
        let error = result.unwrap_err();
        assert!(
            error.contains("token limit") && error.contains("local_list"),
            "{error}"
        );
        assert!(chunks.iter().all(|chunk| chunk.tool_calls.is_none()));
        // Another reason is not blamed on the limit.
        let other = call("anthropic", "{\"path\": \"/a", &end("tool_use"));
        let (result, _) = reply_of("anthropic", "claude-opus-5-5", &other).await;
        assert!(!result.unwrap_err().contains("token limit"));
    }

    #[test]
    fn a_reply_the_user_stopped_or_gemini_blocked_did_not_break_off() {
        assert!(reply_end(false, &AtomicBool::new(true)).is_ok());
        assert!(reply_end(false, &AtomicBool::new(false)).is_err());
        assert!(gemini_finished(
            &serde_json::json!({"promptFeedback": {"blockReason": "SAFETY"}})
        ));
        assert!(!gemini_finished(
            &serde_json::json!({"candidates": [{"finishReason": ""}]})
        ));
    }
}

/// Maximum SSE buffer size (50 MB) to prevent unbounded memory growth. The tests
/// reach it with one megabyte.
const MAX_BUFFER_SIZE: usize = if cfg!(test) { 1 } else { 50 } * 1024 * 1024;

/// Polls the cancel flag every 200ms. Resolves when cancellation is requested.
/// Used inside `tokio::select!` so that a stuck `stream.next().await` does not
/// block cancellation indefinitely (the exact Ollama-hangs scenario).
pub(crate) async fn wait_for_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Waits for the first answer of a provider unless the user stops before it
/// comes: a slow refusal, or a model being loaded, takes minutes. `None` once
/// stopped, with the last chunk sent as for a reply stopped while it is written.
async fn unless_stopped<T>(
    cancel: &AtomicBool,
    sink: &dyn EventSink,
    stream_id: &str,
    answer: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel) => {
            let last = StreamChunk { done: true, ..StreamChunk::default() };
            sink.emit_stream_chunk(stream_id, &last);
            None
        }
        answer = answer => Some(answer),
    }
}

/// App-control event: the model runs without the tools it was offered.
pub const TOOLS_REFUSED: &str = "ai-tools-refused";

/// Stream chunk emitted to frontend
#[derive(Debug, Clone, Default, Serialize)]
pub struct StreamChunk {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_turn: Option<crate::ai_native::NativeTurn>,
    pub content: String,
    pub done: bool,
    pub tool_calls: Option<Vec<AIToolCall>>,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    /// Reasoning text, from the providers that send it apart
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// True when a thinking block has finished
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_done: Option<bool>,
    /// Anthropic prompt caching: tokens written to cache
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u32>,
    /// Anthropic prompt caching: tokens read from cache
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u32>,
}

/// Cancel an active stream by its ID.
#[tauri::command]
pub async fn ai_cancel_stream(stream_id: String) -> Result<(), String> {
    if let Some(cancel) = ACTIVE_STREAMS.lock().unwrap().get(&stream_id) {
        cancel.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// Start streaming AI response, emitting chunks via Tauri events (GUI wrapper)
#[tauri::command]
pub async fn ai_chat_stream(
    app: AppHandle,
    request: AIRequest,
    stream_id: String,
) -> Result<(), String> {
    let sink = crate::ai_core::tauri_impl::TauriEventSink::new(app);
    ai_chat_stream_with_sink(&sink, request, &stream_id).await
}

/// Holds back an answer whose calls could not go back with their results: once
/// they have run, the next request would be refused and the results lost.
struct TurnGate<'a> {
    sink: &'a dyn EventSink,
    request: &'a AIRequest,
    refused: Mutex<Option<String>>,
}

impl EventSink for TurnGate<'_> {
    fn emit_stream_chunk(&self, stream_id: &str, chunk: &StreamChunk) {
        match crate::ai_native::fits_history(
            self.request,
            chunk.native_turn.as_ref(),
            chunk.tool_calls.as_ref(),
        ) {
            Ok(()) => self.sink.emit_stream_chunk(stream_id, chunk),
            Err(error) => *self.refused.lock().unwrap() = Some(error.to_string()),
        }
    }

    fn emit_tool_progress(&self, progress: &crate::ai_core::ToolProgress) {
        self.sink.emit_tool_progress(progress);
    }

    fn emit_app_control(&self, event_name: &str, payload: &serde_json::Value) {
        self.sink.emit_app_control(event_name, payload);
    }
}

/// Backend-agnostic streaming: works with any EventSink (GUI or CLI).
pub async fn ai_chat_stream_with_sink(
    sink: &dyn EventSink,
    request: AIRequest,
    stream_id: &str,
) -> Result<(), String> {
    crate::ai::validate_provider_endpoint(&request.provider_type, &request.base_url)
        .map_err(|e| e.to_string())?;
    let mut request = request;
    request.base_url = crate::ai::provider_base_url(&request.provider_type, &request.base_url);
    crate::ai_native::validate_history(&request).map_err(|e| e.to_string())?;
    // Register a cancellation flag for this stream
    let cancel = Arc::new(AtomicBool::new(false));
    ACTIVE_STREAMS
        .lock()
        .unwrap()
        .insert(stream_id.to_string(), Arc::clone(&cancel));
    let registration = StreamRegistration {
        id: stream_id,
        cancel: Arc::clone(&cancel),
    };

    // Clamp top_p to [0.0, 1.0], top_k to [1, 500], and thinking_budget to [0, 128000]
    request.top_p = request.top_p.map(|v| v.clamp(0.0, 1.0));
    request.top_k = request.top_k.map(|v| v.clamp(1, 500));
    request.thinking_budget = request.thinking_budget.map(|v| v.clamp(0, 128_000));

    let client = &*AI_STREAM_CLIENT;
    let out = sink;
    let gate = TurnGate {
        sink,
        request: &request,
        refused: Mutex::new(None),
    };
    let sink = &gate;

    let result = if crate::ai_native::modern_anthropic(&request)
        || crate::ai_native::modern_chat(&request)
    {
        crate::ai_native::stream(client, &request, sink, stream_id, &cancel).await
    } else {
        match request.provider_type {
            AIProviderType::Google => {
                stream_gemini(client, &request, sink, stream_id, &cancel).await
            }
            AIProviderType::Anthropic => {
                stream_anthropic(client, &request, sink, stream_id, &cancel).await
            }
            AIProviderType::OpenAI if request.use_responses_api.unwrap_or(false) => {
                stream_openai_responses(client, &request, sink, stream_id, &cancel).await
            }
            AIProviderType::Ollama => {
                stream_ollama(client, &request, sink, stream_id, &cancel).await
            }
            // OpenAI, xAI, OpenRouter, Custom all use OpenAI-compatible SSE
            _ => stream_openai(client, &request, sink, stream_id, &cancel).await,
        }
    };

    // Deregister stream
    drop(registration);

    let refused = gate.refused.lock().unwrap().take();
    match result.and_then(|()| refused.map_or(Ok(()), |error| Err(error.into()))) {
        Ok(()) => Ok(()),
        Err(e) => {
            // The provider's words can repeat the key.
            let safe_msg = provider_error_text(&e.to_string(), request.api_key.as_deref(), 2000);
            out.emit_stream_chunk(
                stream_id,
                &StreamChunk {
                    native_turn: None,
                    content: format!("Error: {}", safe_msg),
                    done: true,
                    tool_calls: None,
                    input_tokens: None,
                    output_tokens: None,
                    thinking: None,
                    thinking_done: None,
                    cache_creation_input_tokens: None,
                    cache_read_input_tokens: None,
                },
            );
            Err(safe_msg)
        }
    }
}

fn emit_responses_update(
    sink: &dyn EventSink,
    stream_id: &str,
    update: crate::openai_responses::ResponsesStreamUpdate,
    request: &AIRequest,
) {
    sink.emit_stream_chunk(
        stream_id,
        &StreamChunk {
            native_turn: update
                .output
                .and_then(|output| crate::ai_native::capture(request, output)),
            content: update.content.unwrap_or_default(),
            done: update.done,
            tool_calls: update.tool_calls,
            input_tokens: update.input_tokens,
            output_tokens: update.output_tokens,
            thinking: None,
            thinking_done: None,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
        },
    );
}

// First-party OpenAI Responses SSE. Other OpenAI-compatible providers remain
// on their own Chat Completions dialect until a provider-specific adapter says
// otherwise; API compatibility does not imply identical event semantics.
async fn stream_openai_responses(
    client: &Client,
    request: &AIRequest,
    sink: &dyn EventSink,
    stream_id: &str,
    cancel: &AtomicBool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let api_key = request.api_key.as_ref().ok_or("Missing API key")?;
    let url = format!("{}/responses", request.base_url.trim_end_matches('/'));
    let body = crate::openai_responses::build_request_body(request, true)?;
    let response = tokio::select! {
        biased;
        _ = wait_for_cancel(cancel) => return Ok(()),
        response = client.post(url).bearer_auth(api_key).json(&body).send() => response?,
    };
    if !response.status().is_success() {
        let status = response.status();
        let body = crate::ai::read_response_text_bounded(response, crate::ai::MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_else(|e| e.to_string());
        let detail = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .pointer("/error/message")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| provider_error_text(&body, Some(api_key), 500));
        return Err(format!("HTTP {}: {}", status, detail).into());
    }

    let mut budget =
        crate::ai::StreamReplyBudget::from_response(&response, crate::ai::MAX_STREAM_BODY_BYTES)?;
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut raw_buffer = Vec::new();
    let mut state = crate::openai_responses::ResponsesStreamAccumulator::default();
    let mut cancelled = false;

    loop {
        let chunk = tokio::select! {
            biased;
            _ = wait_for_cancel(cancel) => {
                cancelled = true;
                break;
            }
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else { break };
        let bytes = chunk?;
        budget.add(bytes.len())?;
        raw_buffer.extend_from_slice(&bytes);
        match String::from_utf8(std::mem::take(&mut raw_buffer)) {
            Ok(text) => buffer.push_str(&text),
            Err(error) => {
                let valid_up_to = error.utf8_error().valid_up_to();
                let bytes = error.into_bytes();
                buffer.push_str(std::str::from_utf8(&bytes[..valid_up_to]).unwrap_or_default());
                raw_buffer = bytes[valid_up_to..].to_vec();
            }
        }
        if buffer.len() > MAX_BUFFER_SIZE {
            return Err("Responses stream buffer exceeded 50MB limit".into());
        }

        while let Some(line_end) = buffer.find('\n') {
            let line = buffer[..line_end].trim().to_string();
            buffer.drain(..=line_end);
            let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            // Skip a non-JSON data payload, as Chat Completions / Anthropic / Gemini do.
            let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else {
                log::debug!("skipped non-JSON Responses SSE payload");
                continue;
            };
            if let Some(update) = state.ingest(&event)? {
                emit_responses_update(sink, stream_id, update, request);
                if state.completed() {
                    return Ok(());
                }
            }
        }
    }

    let remaining = buffer.trim();
    if let Some(data) = remaining.strip_prefix("data:").map(str::trim) {
        if !data.is_empty() && data != "[DONE]" {
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(data) {
                if let Some(update) = state.ingest(&event)? {
                    emit_responses_update(sink, stream_id, update, request);
                    if state.completed() {
                        return Ok(());
                    }
                }
            }
        }
    }

    if cancelled && !state.completed() {
        emit_responses_update(sink, stream_id, state.finish(), request);
    }
    crate::openai_responses::responses_stream_end(cancelled, state.completed()).map_err(Into::into)
}

/// A provider names why a reply ended in its last event; before that the field
/// is missing, null or empty.
fn says_finished(reason: &serde_json::Value) -> bool {
    reason.as_str().is_some_and(|reason| !reason.is_empty())
}

/// A prompt Gemini blocks is answered without a candidate that could end.
fn gemini_finished(event: &serde_json::Value) -> bool {
    says_finished(&event["candidates"][0]["finishReason"])
        || says_finished(&event["promptFeedback"]["blockReason"])
}

/// `ended`: the provider said that the reply was over. A body that stops before
/// that is a connection closed early: it is an error, and no tool call it had
/// begun is run.
fn reply_end(
    ended: bool,
    cancel: &AtomicBool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if ended || cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    Err("The connection closed before the reply was complete".into())
}

/// Whether an event says that the reply was cut at the limit.
fn says_cut(reason: &serde_json::Value) -> bool {
    crate::ai_native::cut_short(reason.as_str())
}

/// The calls of a finished reply, `cut` at the limit or not. One whose arguments
/// are not whole stops them all, and a reply the user stopped runs none.
fn finished_calls<'a>(
    calls: impl IntoIterator<Item = &'a PartialToolCall>,
    cut: bool,
    cancel: &AtomicBool,
) -> Result<Option<Vec<AIToolCall>>, String> {
    let mut calls = calls.into_iter().peekable();
    if calls.peek().is_none() || cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    calls
        .map(|call| {
            Ok(AIToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: crate::ai_native::whole_arguments(&call.name, &call.arguments)?,
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .and_then(|calls| crate::ai_native::uncut_calls(cut, Some(calls)))
}

/// The pieces of the tool calls of a Chat Completions stream, one list for each
/// delta. They are put together once the reply is over: a piece without a place
/// can be told only by what comes after it.
type CallPieces = Vec<Vec<serde_json::Value>>;

/// Sets the pieces of `parsed` aside. An empty list is no delta of calls: the
/// next piece goes on with the call before it.
fn keep_pieces(pieces: &mut CallPieces, parsed: &mut serde_json::Value) {
    let calls = parsed.pointer_mut("/choices/0/delta/tool_calls");
    if let Some(calls) = calls.and_then(serde_json::Value::as_array_mut) {
        if !calls.is_empty() {
            pieces.push(std::mem::take(calls));
        }
    }
}

/// A call as [`place_calls`] finds it out, piece by piece.
#[derive(Default)]
struct FoundCall {
    name: String,
    arguments: String,
    /// Every id its pieces had.
    ids: Vec<String>,
    /// A delta had pieces of this call and of another.
    together: bool,
    /// Its arguments could have filled another call as well.
    guessed_arguments: bool,
}

fn not_told_apart(tool: &str) -> String {
    let tool = if tool.is_empty() { "a tool" } else { tool };
    format!("The calls to {tool} cannot be told apart, so none was run.")
}

/// Writes in every piece the place of its call, when a server left out any.
///
/// An id is the id of one call, unless the server shows that it gives one to
/// every piece: none comes back, and one is on a piece that is no call alone.
/// Or it gives one to every call: two places it says, or two tools, are two.
/// What can be read as one call and as two is an error, so nothing runs.
fn place_calls(deltas: &mut CallPieces) -> Result<(), String> {
    use crate::ai_native::{arguments_text, empty_call, repeats_arguments, whole_arguments};
    let id_of = |piece: &serde_json::Value| piece["id"].as_str().unwrap_or_default().to_owned();
    let name_of = |piece: &serde_json::Value| {
        let name = piece["function"]["name"].as_str();
        name.unwrap_or_default().to_owned()
    };
    // What cannot be read is an error later, in `add_calls`.
    let text_of = |piece: &serde_json::Value| {
        let sent = &piece["function"]["arguments"];
        let text = arguments_text("", "", sent).unwrap_or_else(|_| sent.to_string());
        Some(text).filter(|text| !text.trim().is_empty())
    };
    let whole = |text: &str| whole_arguments("a tool", text).is_ok();
    let contained = |first: &str, second: &Option<String>| {
        let fields = |text: &str| whole_arguments("a tool", text).ok();
        let second = second.as_deref().and_then(fields).unwrap_or_default();
        let first = fields(first).unwrap_or_default();
        let mut first = first.as_object().into_iter().flatten();
        first.all(|(name, value)| second.get(name) == Some(value))
    };

    let said = || deltas.iter().flatten().filter(|piece| !empty_call(piece));
    let (placed, unplaced): (Vec<_>, Vec<_>) = said().partition(|piece| piece["index"].is_u64());
    if unplaced.is_empty() {
        return Ok(());
    }
    let ids = |pieces: &[&serde_json::Value]| {
        let ids = pieces.iter().map(|piece| id_of(piece));
        ids.filter(|id| !id.is_empty()).collect::<BTreeSet<_>>()
    };
    let (placed_ids, unplaced_ids) = (ids(&placed), ids(&unplaced));
    // A server can leave out the place when it is zero.
    let leaves_out_zero = !placed.is_empty()
        && placed.iter().all(|piece| piece["index"] != 0)
        && unplaced_ids.len() <= 1
        && unplaced_ids.is_disjoint(&placed_ids);
    if leaves_out_zero {
        let pieces = deltas.iter_mut().flatten();
        for piece in pieces.filter(|piece| !empty_call(piece) && !piece["index"].is_u64()) {
            piece["index"] = 0.into();
        }
        return Ok(());
    }
    // Every id but the first piece's own is on its own piece when it changes
    // with each, and then no piece is without one.
    let returns = {
        let mut seen = BTreeSet::new();
        let mut every = said().map(id_of).filter(|id| !id.is_empty());
        every.any(|id| !seen.insert(id))
            || unplaced
                .iter()
                .skip(1)
                .any(|piece| id_of(piece).is_empty() && text_of(piece).is_some())
    };
    let changes = !returns
        && unplaced.iter().any(|piece| {
            !id_of(piece).is_empty()
                && (name_of(piece).is_empty() || text_of(piece).is_some_and(|text| !whole(&text)))
        });

    let mut calls: Vec<FoundCall> = Vec::new();
    let mut by_index = BTreeMap::new();
    // The calls of the last delta, by their position in it.
    let mut last: Vec<Option<usize>> = Vec::new();
    for delta in deltas.iter_mut() {
        let (pieces, known) = (delta.len(), calls.len());
        let mut here = Vec::with_capacity(pieces);
        for (position, piece) in delta.iter_mut().enumerate() {
            // The call this position goes on with, unless more than one could be.
            let next = if last.len() == pieces {
                last[position]
            } else if known == pieces {
                Some(position)
            } else if last.len() < pieces {
                last.get(position).copied().flatten()
            } else {
                None
            };
            if empty_call(piece) {
                here.push(next);
                continue;
            }
            let unclear = last.len() > pieces && known != pieces;
            let (id, name, text) = (id_of(piece), name_of(piece), text_of(piece));
            let undecided = || Err(not_told_apart(&name));
            // Two whole calls in one delta are two, also when a server gives
            // every call the same id. One whose fields are all in the second is
            // the same said again, however it is written, or is not whole.
            let stands = !name.is_empty() && text.as_deref().is_some_and(&whole);
            let another = |place: usize| {
                let differs = !contained(&calls[place].arguments, &text);
                stands && here.contains(&Some(place)) && differs
            };
            // A place the server says is of one call, and a call has one place.
            let index = piece["index"].as_u64();
            let elsewhere = |place: usize| {
                let mut said = by_index.iter().filter(|(_, used)| **used == place);
                index.is_some_and(|index| said.any(|(at, _)| *at != index))
            };
            let own: Vec<usize> = (0..calls.len())
                .filter(|place| {
                    let call = &calls[*place];
                    let same_tool = name.is_empty() || call.name.is_empty() || call.name == name;
                    let same_id = !id.is_empty() && call.ids.contains(&id);
                    same_id && same_tool && !another(*place) && !elsewhere(*place)
                })
                .collect();
            let bound = index.and_then(|index| by_index.get(&index).copied());
            // A call without an id yet does not take the one of another tool, nor one
            // that another call has when no name says whose it is.
            let foreign = |place: usize| {
                let called = &calls[place].name;
                let other = !called.is_empty() && *called != name;
                let theirs = if name.is_empty() {
                    !own.is_empty()
                } else {
                    other
                };
                !id.is_empty() && calls[place].ids.is_empty() && theirs
            };
            if bound.is_some_and(foreign) {
                return undecided();
            }
            // One not said yet can be that of a call that came without any.
            let guess = index
                .and_then(|index| usize::try_from(index).ok())
                .filter(|place| *place < calls.len())
                .filter(|place| by_index.values().all(|used| used != place));
            let same_id = match own[..] {
                // An inferred call must not take over a place the server already
                // gave to another. Conflicting identities cannot be reconciled.
                [] => None,
                _ if bound
                    .is_some_and(|place| own.contains(&place) || calls[place].ids.is_empty()) =>
                {
                    bound
                }
                _ if bound.is_some() => return undecided(),
                [one] => Some(one),
                [first, ..] if text.is_none() => Some(first),
                // The id says nothing here. With a name it can only be one said
                // again, when all are over. Without one it is of the call it goes
                // on with, unless it could be one said again too.
                _ => {
                    let said = &piece["function"]["arguments"];
                    let again = |place: &usize| repeats_arguments(&calls[*place].arguments, said);
                    let over = |place: &usize| {
                        let before = &calls[*place].arguments;
                        !before.is_empty() && whole(before)
                    };
                    let found = if name.is_empty() {
                        let on = if index.is_some() { guess } else { next };
                        on.filter(|place| own.contains(place))
                    } else {
                        own.iter().copied().find(|place| again(place))
                    };
                    let repeated = own.iter().any(again);
                    if found.is_none() || (repeated && !own.iter().all(over)) {
                        return undecided();
                    }
                    found
                }
            };
            // The piece would put its name on the call of another tool.
            let renames = |place: usize| {
                let call = &calls[place];
                let other = !name.is_empty() && !call.name.is_empty() && call.name != name;
                other && !call.ids.is_empty()
            };
            let place = if let Some(index) = index {
                let said = same_id.or(bound);
                if said.is_none() && guess.is_some_and(renames) {
                    return undecided();
                }
                let place = said.or(guess);
                by_index.insert(index, place.unwrap_or(calls.len()));
                place
            } else if same_id.is_some() {
                same_id
            } else if id.is_empty() || name.is_empty() {
                // Nothing says that it is another call.
                if unclear && (text.is_some() || !name.is_empty()) {
                    return undecided();
                }
                let place = next.or(if unclear { last[position] } else { None });
                if place.is_some_and(renames) {
                    let named = calls.iter().position(|call| call.name == name);
                    if text.is_some() || named.is_none() {
                        return undecided();
                    }
                    named
                } else {
                    place
                }
            } else {
                let near = if unclear {
                    last.iter().flatten().copied().collect()
                } else {
                    Vec::from_iter(next)
                };
                let same_tool = |place: &usize| {
                    let call: &FoundCall = &calls[*place];
                    call.name.is_empty() || call.name == name
                };
                let mut same: Vec<usize> = near.into_iter().filter(same_tool).collect();
                let filled = |place: &usize| !calls[*place].arguments.is_empty();
                if same.is_empty() && changes {
                    // With an id on every piece only the name leads back to a
                    // call left open beside one of another tool.
                    let open = |place: &usize| {
                        let call = &calls[*place];
                        let open = !(filled(place) && whole(&call.arguments));
                        call.together && call.name == name && open
                    };
                    let before = (0..calls.len()).filter(|place| !here.contains(&Some(*place)));
                    same = before.filter(open).collect();
                }
                match same[..] {
                    [] => None,
                    [one] if calls[one].ids.is_empty() => Some(one),
                    _ if returns => None,
                    [one] if changes => {
                        let over = text.is_some() && filled(&one) && whole(&calls[one].arguments);
                        (!over).then_some(one)
                    }
                    _ if !changes && text.is_some() && same.iter().all(filled) => None,
                    _ => return undecided(),
                }
            };
            let place = place.unwrap_or(calls.len());
            if place == calls.len() {
                calls.push(FoundCall::default());
            }
            // With two calls open a lone set of arguments can fill either.
            // If repeated, there is no telling one filled call from two.
            let sent = &piece["function"]["arguments"];
            let repeated = repeats_arguments(&calls[place].arguments, sent);
            if repeated && calls[place].guessed_arguments {
                return undecided();
            }
            if index.is_none()
                && pieces == 1
                && known > 1
                && (id.is_empty() || own.len() > 1)
                && text.as_deref().is_some_and(&whole)
            {
                let mut eligible = calls.iter().filter(|call| {
                    (id.is_empty() || call.ids.contains(&id))
                        && (name.is_empty() || call.name == name)
                });
                let empty = eligible
                    .clone()
                    .filter(|call| call.arguments.is_empty())
                    .count();
                if empty > 0 && eligible.any(|call| repeats_arguments(&call.arguments, sent)) {
                    return undecided();
                }
                calls[place].guessed_arguments = empty > 1;
            }
            let call = &mut calls[place];
            if !id.is_empty() {
                call.ids.push(id);
            }
            if !name.is_empty() {
                call.name = name;
            }
            if !repeated {
                call.arguments += &text.unwrap_or_default();
            }
            piece["index"] = place.into();
            here.push(Some(place));
        }
        let touched: BTreeSet<usize> = here.iter().flatten().copied().collect();
        if touched.len() > 1 {
            for place in touched {
                calls[place].together = true;
            }
        }
        last = here;
    }
    // With one id for both, two calls against the order of their places were
    // told apart too late to know which came first.
    let places = || by_index.values().map(|place| (*place, &calls[*place]));
    let turned = places()
        .zip(places().skip(1))
        .find(|((first, call), (second, after))| {
            first > second && call.ids.iter().any(|id| after.ids.contains(id))
        });
    match turned {
        Some(((_, call), _)) => Err(not_told_apart(&call.name)),
        None => Ok(()),
    }
}

/// The calls of a reply that is over, and `turn` with their pieces. A reply the
/// user stopped runs none, so what is wrong in its calls is no error.
fn joined_calls(
    pieces: &mut CallPieces,
    turn: &mut crate::ai_native::ChatTurn,
    cut: bool,
    cancel: &AtomicBool,
) -> Result<Option<Vec<AIToolCall>>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    place_calls(pieces)?;
    let mut calls = BTreeMap::new();
    for delta in pieces.iter() {
        turn.add_calls(delta);
        add_calls(&mut calls, delta)?;
    }
    finished_calls(calls.values(), cut, cancel)
}

/// Adds the pieces of a delta to the calls they belong to.
fn add_calls(
    calls: &mut BTreeMap<u64, PartialToolCall>,
    delta: &[serde_json::Value],
) -> Result<(), String> {
    for (place, piece) in crate::ai_native::call_places(delta) {
        let call = calls.entry(place).or_default();
        // Another id is another call, also when its arguments are the same.
        let id = piece["id"].as_str().unwrap_or_default();
        let same_call = id.is_empty() || call.id.is_empty() || id == call.id;
        let name = piece["function"]["name"].as_str().unwrap_or(&call.name);
        let named = !name.is_empty() && !call.name.is_empty();
        if named && name != call.name && !call.arguments.is_empty() {
            // Two calls in one place: the second would run with the arguments of the first.
            return Err(format!(
                "The calls to {} and {name} came as one, so neither was run.",
                call.name
            ));
        }
        // Some servers repeat both, empty, in every later piece.
        for (kept, said) in [
            (&mut call.id, &piece["id"]),
            (&mut call.name, &piece["function"]["name"]),
        ] {
            if let Some(said) = said.as_str().filter(|said| !said.is_empty()) {
                *kept = said.to_string();
            }
        }
        let sent = &piece["function"]["arguments"];
        if same_call && crate::ai_native::repeats_arguments(&call.arguments, sent) {
            continue;
        }
        call.arguments += &crate::ai_native::arguments_text(&call.name, &call.arguments, sent)?;
    }
    Ok(())
}

// OpenAI-compatible SSE streaming (OpenAI, xAI, OpenRouter, Custom)
async fn stream_openai(
    client: &Client,
    request: &AIRequest,
    sink: &dyn EventSink,
    stream_id: &str,
    cancel: &AtomicBool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let url = format!(
        "{}/chat/completions",
        request.base_url.trim_end_matches('/')
    );
    let api_key = request.api_key.as_ref().ok_or("Missing API key")?;

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {}", api_key).parse()?,
    );

    if request.provider_type == AIProviderType::OpenRouter {
        headers.insert("HTTP-Referer", "https://aeroftp.app".parse()?);
        headers.insert("X-Title", "AeroFTP".parse()?);
    }

    #[derive(Serialize)]
    struct OpenAIStreamRequest {
        model: String,
        messages: Vec<serde_json::Value>,
        stream: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_tokens: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        temperature: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<serde_json::Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        top_p: Option<f64>,
    }

    let messages = crate::ai_native::chat_messages(request)?;

    // Build tools with strict mode for providers that support structured outputs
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
                        obj.insert("additionalProperties".to_string(), serde_json::json!(false));
                    }
                }
                let mut func = serde_json::json!({
                    "name": d.name,
                    "description": d.description,
                    "parameters": params,
                });
                if supports_strict {
                    func["strict"] = serde_json::json!(true);
                }
                serde_json::json!({
                    "type": "function",
                    "function": func,
                })
            })
            .collect()
    });

    let stream_req = OpenAIStreamRequest {
        model: request.model.clone(),
        messages,
        stream: true,
        max_tokens: request.max_tokens,
        temperature: request.temperature,
        tools,
        top_p: request.top_p,
    };

    // Convert to Value so we can inject reasoning_effort for o3
    let mut body = serde_json::to_value(&stream_req).map_err(
        |e| -> Box<dyn std::error::Error + Send + Sync> {
            format!("Failed to serialize request: {}", e).into()
        },
    )?;

    // Request token usage in the final streaming chunk (OpenAI-compat providers)
    // Note: some providers (Cohere, Perplexity) reject unknown fields like stream_options
    let supports_stream_options = !matches!(
        request.provider_type,
        AIProviderType::Cohere | AIProviderType::Perplexity | AIProviderType::Bedrock
    );
    if supports_stream_options {
        body["stream_options"] = serde_json::json!({ "include_usage": true });
    }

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
    if matches!(request.provider_type, AIProviderType::Kimi) && request.web_search.unwrap_or(false)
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
    if matches!(request.provider_type, AIProviderType::Qwen) && request.web_search.unwrap_or(false)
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

    let answer = crate::ai::post_openai_chat(client, &url, headers, body);
    let Some(answer) = unless_stopped(cancel, sink, stream_id, answer).await else {
        return Ok(());
    };
    let response = match answer? {
        Ok(response) => response,
        Err((status, error)) => {
            let error = provider_error_text(&error, request.api_key.as_deref(), 500);
            return Err(format!("HTTP {}: {}", status, error).into());
        }
    };
    let mut budget =
        crate::ai::StreamReplyBudget::from_response(&response, crate::ai::MAX_STREAM_BODY_BYTES)?;
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut raw_buffer: Vec<u8> = Vec::new();
    let mut pieces = CallPieces::new();
    let mut done_emitted = false;
    let mut ended = false;
    let mut cut = false;
    let mut had_reasoning = false;
    let mut turn = crate::ai_native::ChatTurn::default();
    let mut stream_input_tokens: Option<u32> = None;
    let mut stream_output_tokens: Option<u32> = None;

    loop {
        let chunk = tokio::select! {
            biased;
            c = stream.next() => c,
            _ = wait_for_cancel(cancel) => break,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let bytes = chunk?;
        budget.add(bytes.len())?;
        raw_buffer.extend_from_slice(&bytes);
        match String::from_utf8(std::mem::take(&mut raw_buffer)) {
            Ok(s) => buffer.push_str(&s),
            Err(e) => {
                let valid_up_to = e.utf8_error().valid_up_to();
                let bytes = e.into_bytes();
                buffer.push_str(std::str::from_utf8(&bytes[..valid_up_to]).unwrap_or_default());
                raw_buffer = bytes[valid_up_to..].to_vec();
            }
        }
        if buffer.len() > MAX_BUFFER_SIZE {
            return Err("Stream buffer exceeded 50MB limit".into());
        }

        while let Some(line_end) = buffer.find('\n') {
            let line = buffer[..line_end].trim().to_string();
            buffer.drain(..=line_end);

            if line.is_empty() || line == "data: [DONE]" {
                if line == "data: [DONE]" {
                    // If reasoning was emitted, signal thinking_done before final done
                    if had_reasoning {
                        sink.emit_stream_chunk(
                            stream_id,
                            &StreamChunk {
                                native_turn: None,
                                content: String::new(),
                                done: false,
                                tool_calls: None,
                                input_tokens: None,
                                output_tokens: None,
                                thinking: None,
                                thinking_done: Some(true),
                                cache_creation_input_tokens: None,
                                cache_read_input_tokens: None,
                            },
                        );
                    }
                    let mut tool_calls = joined_calls(&mut pieces, &mut turn, cut, cancel)?;
                    sink.emit_stream_chunk(
                        stream_id,
                        &StreamChunk {
                            native_turn: turn.finish(request, tool_calls.as_mut()),
                            content: String::new(),
                            done: true,
                            tool_calls,
                            input_tokens: stream_input_tokens,
                            output_tokens: stream_output_tokens,
                            thinking: None,
                            thinking_done: None,
                            cache_creation_input_tokens: None,
                            cache_read_input_tokens: None,
                        },
                    );
                    done_emitted = true;
                    ended = true;
                }
                continue;
            }

            if let Some(data) = line.strip_prefix("data: ") {
                if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(data) {
                    ended |= says_finished(&parsed["choices"][0]["finish_reason"]);
                    cut |= says_cut(&parsed["choices"][0]["finish_reason"]);
                    keep_pieces(&mut pieces, &mut parsed);
                    turn.add_delta(&parsed["choices"][0]["delta"]);
                    // Extract usage from the final chunk (requires stream_options.include_usage)
                    if let Some(usage) = parsed.get("usage") {
                        if let Some(prompt) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
                            stream_input_tokens = Some(prompt as u32);
                        }
                        if let Some(completion) =
                            usage.get("completion_tokens").and_then(|v| v.as_u64())
                        {
                            stream_output_tokens = Some(completion as u32);
                        }
                    }
                    if let Some(delta) = parsed["choices"][0]["delta"].as_object() {
                        // Text content
                        if let Some(content) = delta.get("content").and_then(|c| c.as_str()) {
                            sink.emit_stream_chunk(
                                stream_id,
                                &StreamChunk {
                                    native_turn: None,
                                    content: content.to_string(),
                                    done: false,
                                    tool_calls: None,
                                    input_tokens: None,
                                    output_tokens: None,
                                    thinking: None,
                                    thinking_done: None,
                                    cache_creation_input_tokens: None,
                                    cache_read_input_tokens: None,
                                },
                            );
                        }
                        // Detect OpenAI o3 reasoning/thinking content
                        if let Some(reasoning) = delta
                            .get("reasoning_content")
                            .or_else(|| delta.get("reasoning"))
                            .and_then(|r| r.as_str())
                        {
                            if !reasoning.is_empty() {
                                had_reasoning = true;
                                sink.emit_stream_chunk(
                                    stream_id,
                                    &StreamChunk {
                                        native_turn: None,
                                        content: String::new(),
                                        done: false,
                                        tool_calls: None,
                                        input_tokens: None,
                                        output_tokens: None,
                                        thinking: Some(reasoning.to_string()),
                                        thinking_done: None,
                                        cache_creation_input_tokens: None,
                                        cache_read_input_tokens: None,
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // Process remaining buffer data after stream closes
    if !buffer.trim().is_empty() {
        let line = buffer.trim().to_string();
        if line == "data: [DONE]" {
            ended = true;
        } else if let Some(data) = line.strip_prefix("data: ") {
            if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(data) {
                ended |= says_finished(&parsed["choices"][0]["finish_reason"]);
                cut |= says_cut(&parsed["choices"][0]["finish_reason"]);
                keep_pieces(&mut pieces, &mut parsed);
                turn.add_delta(&parsed["choices"][0]["delta"]);
                if let Some(delta) = parsed["choices"][0]["delta"].as_object() {
                    if let Some(content) = delta.get("content").and_then(|c| c.as_str()) {
                        sink.emit_stream_chunk(
                            stream_id,
                            &StreamChunk {
                                native_turn: None,
                                content: content.to_string(),
                                done: false,
                                tool_calls: None,
                                input_tokens: None,
                                output_tokens: None,
                                thinking: None,
                                thinking_done: None,
                                cache_creation_input_tokens: None,
                                cache_read_input_tokens: None,
                            },
                        );
                    }
                }
            }
        }
    }

    reply_end(ended, cancel)?;

    // Ensure done is always emitted even if stream closes without [DONE]
    if !done_emitted {
        // If reasoning was emitted, signal thinking_done before final done
        if had_reasoning {
            sink.emit_stream_chunk(
                stream_id,
                &StreamChunk {
                    native_turn: None,
                    content: String::new(),
                    done: false,
                    tool_calls: None,
                    input_tokens: None,
                    output_tokens: None,
                    thinking: None,
                    thinking_done: Some(true),
                    cache_creation_input_tokens: None,
                    cache_read_input_tokens: None,
                },
            );
        }
        let mut tool_calls = joined_calls(&mut pieces, &mut turn, cut, cancel)?;
        sink.emit_stream_chunk(
            stream_id,
            &StreamChunk {
                native_turn: turn.finish(request, tool_calls.as_mut()),
                content: String::new(),
                done: true,
                tool_calls,
                input_tokens: stream_input_tokens,
                output_tokens: stream_output_tokens,
                thinking: None,
                thinking_done: None,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        );
    }

    Ok(())
}

// Anthropic streaming (content_block_delta events)
async fn stream_anthropic(
    client: &Client,
    request: &AIRequest,
    sink: &dyn EventSink,
    stream_id: &str,
    cancel: &AtomicBool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let api_key = request.api_key.as_ref().ok_or("Missing API key")?;
    let url = crate::ai::anthropic_messages_url(&request.base_url);

    let tools: Option<Vec<serde_json::Value>> = request.tools.as_ref().map(|defs| {
        let len = defs.len();
        defs.iter()
            .enumerate()
            .map(|(i, d)| {
                let mut tool = serde_json::json!({
                    "name": d.name,
                    "description": d.description,
                    "input_schema": d.parameters,
                });
                // Cache breakpoint on last tool: caches the entire tools array (~4-5K tokens)
                if i == len - 1 {
                    tool["cache_control"] = serde_json::json!({ "type": "ephemeral" });
                }
                tool
            })
            .collect()
    });

    // Extract system message for top-level system parameter with cache_control
    let system_text: Option<String> = request
        .messages
        .iter()
        .find(|m| m.role == "system")
        .map(|m| m.content.clone());

    // Build base body: filter system messages from the messages array
    let mut body = serde_json::json!({
        "model": request.model,
        "messages": crate::ai_native::anthropic_messages(request)?,
        "max_tokens": request.max_tokens.unwrap_or(4096),
        "temperature": request.temperature,
        "stream": true,
        "tools": tools,
    });

    // Set system prompt as top-level parameter with cache_control for prompt caching
    if let Some(sys) = &system_text {
        body["system"] = serde_json::json!([{
            "type": "text",
            "text": sys,
            "cache_control": { "type": "ephemeral" }
        }]);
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

    let answer = crate::ai::with_anthropic_auth(client.post(&url), api_key)
        .header("content-type", "application/json")
        .json(&body)
        .send();
    let Some(response) = unless_stopped(cancel, sink, stream_id, answer).await else {
        return Ok(());
    };
    let response = response?;

    if !response.status().is_success() {
        let status = response.status();
        let body = crate::ai::read_response_text_bounded(response, crate::ai::MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_else(|e| e.to_string());
        let error = provider_error_text(&body, Some(api_key), 500);
        return Err(format!("HTTP {}: {}", status, error).into());
    }
    let mut budget =
        crate::ai::StreamReplyBudget::from_response(&response, crate::ai::MAX_STREAM_BODY_BYTES)?;
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut raw_buffer: Vec<u8> = Vec::new();
    let mut tool_calls: Vec<PartialToolCall> = Vec::new();
    let mut opened_with = serde_json::Value::Null;
    let mut current_tool_index: Option<usize> = None;
    let mut input_tokens: Option<u32> = None;
    let mut output_tokens: Option<u32> = None;
    let mut cache_creation_input_tokens: Option<u32> = None;
    let mut cache_read_input_tokens: Option<u32> = None;
    let mut is_thinking = false;
    // The turn that goes back with the results, unless an event does not fit it.
    let mut turn = crate::ai_native::StreamState::default();
    let mut turn_holds = true;
    let mut done_emitted = false;
    let mut ended = false;
    let mut cut = false;

    loop {
        let chunk = tokio::select! {
            biased;
            c = stream.next() => c,
            _ = wait_for_cancel(cancel) => break,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let bytes = chunk?;
        budget.add(bytes.len())?;
        raw_buffer.extend_from_slice(&bytes);
        match String::from_utf8(std::mem::take(&mut raw_buffer)) {
            Ok(s) => buffer.push_str(&s),
            Err(e) => {
                let valid_up_to = e.utf8_error().valid_up_to();
                let bytes = e.into_bytes();
                buffer.push_str(std::str::from_utf8(&bytes[..valid_up_to]).unwrap_or_default());
                raw_buffer = bytes[valid_up_to..].to_vec();
            }
        }
        if buffer.len() > MAX_BUFFER_SIZE {
            return Err("Stream buffer exceeded 50MB limit".into());
        }

        while let Some(line_end) = buffer.find('\n') {
            let line = buffer[..line_end].trim().to_string();
            buffer.drain(..=line_end);

            if line.is_empty() {
                continue;
            }

            if let Some(data) = line.strip_prefix("data: ") {
                if let Ok(event) = serde_json::from_str::<serde_json::Value>(data) {
                    let event_type = event["type"].as_str().unwrap_or("");
                    turn_holds &= turn.ingest(&event, true).is_ok();

                    match event_type {
                        "content_block_start" => {
                            let block = &event["content_block"];
                            opened_with = block["input"].clone();
                            match block["type"].as_str() {
                                Some("tool_use") => {
                                    crate::ai_native::names_its_call(block)?;
                                    tool_calls.push(PartialToolCall {
                                        id: block["id"].as_str().unwrap_or("").to_string(),
                                        name: block["name"].as_str().unwrap_or("").to_string(),
                                        arguments: String::new(),
                                    });
                                    current_tool_index = Some(tool_calls.len() - 1);
                                }
                                Some("thinking") => {
                                    is_thinking = true;
                                }
                                _ => {
                                    if is_thinking {
                                        sink.emit_stream_chunk(
                                            stream_id,
                                            &StreamChunk {
                                                native_turn: None,
                                                content: String::new(),
                                                done: false,
                                                tool_calls: None,
                                                input_tokens: None,
                                                output_tokens: None,
                                                thinking: None,
                                                thinking_done: Some(true),
                                                cache_creation_input_tokens: None,
                                                cache_read_input_tokens: None,
                                            },
                                        );
                                        is_thinking = false;
                                    }
                                }
                            }
                        }
                        "content_block_delta" => {
                            let delta = &event["delta"];
                            match delta["type"].as_str() {
                                Some("text_delta") => {
                                    if let Some(text) = delta["text"].as_str() {
                                        sink.emit_stream_chunk(
                                            stream_id,
                                            &StreamChunk {
                                                native_turn: None,
                                                content: text.to_string(),
                                                done: false,
                                                tool_calls: None,
                                                input_tokens: None,
                                                output_tokens: None,
                                                thinking: None,
                                                thinking_done: None,
                                                cache_creation_input_tokens: None,
                                                cache_read_input_tokens: None,
                                            },
                                        );
                                    }
                                }
                                Some("thinking_delta") => {
                                    if let Some(thinking_text) = delta["thinking"].as_str() {
                                        sink.emit_stream_chunk(
                                            stream_id,
                                            &StreamChunk {
                                                native_turn: None,
                                                content: String::new(),
                                                done: false,
                                                tool_calls: None,
                                                input_tokens: None,
                                                output_tokens: None,
                                                thinking: Some(thinking_text.to_string()),
                                                thinking_done: None,
                                                cache_creation_input_tokens: None,
                                                cache_read_input_tokens: None,
                                            },
                                        );
                                    }
                                }
                                Some("input_json_delta") => {
                                    if let (Some(idx), Some(json)) =
                                        (current_tool_index, delta["partial_json"].as_str())
                                    {
                                        if let Some(tc) = tool_calls.get_mut(idx) {
                                            tc.arguments.push_str(json);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        "content_block_stop" => {
                            if is_thinking {
                                sink.emit_stream_chunk(
                                    stream_id,
                                    &StreamChunk {
                                        native_turn: None,
                                        content: String::new(),
                                        done: false,
                                        tool_calls: None,
                                        input_tokens: None,
                                        output_tokens: None,
                                        thinking: None,
                                        thinking_done: Some(true),
                                        cache_creation_input_tokens: None,
                                        cache_read_input_tokens: None,
                                    },
                                );
                                is_thinking = false;
                            }
                            // A server can write them whole where the call opens.
                            let call = current_tool_index.take().map(|at| &mut tool_calls[at]);
                            if let Some(call) = call.filter(|call| call.arguments.trim().is_empty())
                            {
                                call.arguments =
                                    crate::ai_native::arguments_text(&call.name, "", &opened_with)?;
                            }
                        }
                        "message_delta" => {
                            ended |= says_finished(&event["delta"]["stop_reason"]);
                            cut |= says_cut(&event["delta"]["stop_reason"]);
                            if let Some(usage) = event["usage"].as_object() {
                                output_tokens = usage
                                    .get("output_tokens")
                                    .and_then(|v| v.as_u64())
                                    .map(|v| v as u32);
                            }
                        }
                        "message_start" => {
                            if let Some(usage) = event["message"]["usage"].as_object() {
                                input_tokens = usage
                                    .get("input_tokens")
                                    .and_then(|v| v.as_u64())
                                    .map(|v| v as u32);
                                // Extract prompt caching tokens from message_start usage
                                cache_creation_input_tokens = usage
                                    .get("cache_creation_input_tokens")
                                    .and_then(|v| v.as_u64())
                                    .map(|v| v as u32);
                                cache_read_input_tokens = usage
                                    .get("cache_read_input_tokens")
                                    .and_then(|v| v.as_u64())
                                    .map(|v| v as u32);
                            }
                        }
                        "message_stop" => {
                            let tc = finished_calls(&tool_calls, cut, cancel)?;
                            turn.holds_calls(tc.as_ref())?;
                            sink.emit_stream_chunk(
                                stream_id,
                                &StreamChunk {
                                    native_turn: tc
                                        .as_ref()
                                        .filter(|_| turn_holds)
                                        .and_then(|_| turn.claude_turn(request)),
                                    content: String::new(),
                                    done: true,
                                    tool_calls: tc,
                                    input_tokens,
                                    output_tokens,
                                    thinking: None,
                                    thinking_done: None,
                                    cache_creation_input_tokens,
                                    cache_read_input_tokens,
                                },
                            );
                            done_emitted = true;
                            ended = true;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // Process remaining buffer data after stream closes
    if !buffer.trim().is_empty() {
        let line = buffer.trim().to_string();
        if let Some(data) = line.strip_prefix("data: ") {
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(data) {
                turn_holds &= turn.ingest(&event, true).is_ok();
                let event_type = event["type"].as_str().unwrap_or("");
                ended |= event_type == "message_stop"
                    || (event_type == "message_delta"
                        && says_finished(&event["delta"]["stop_reason"]));
                cut |= says_cut(&event["delta"]["stop_reason"]);
                // Emit final text delta if present
                if event_type == "content_block_delta" {
                    if let Some(text) = event["delta"]["text"].as_str() {
                        sink.emit_stream_chunk(
                            stream_id,
                            &StreamChunk {
                                native_turn: None,
                                content: text.to_string(),
                                done: false,
                                tool_calls: None,
                                input_tokens: None,
                                output_tokens: None,
                                thinking: None,
                                thinking_done: None,
                                cache_creation_input_tokens: None,
                                cache_read_input_tokens: None,
                            },
                        );
                    }
                }
            }
        }
    }

    reply_end(ended, cancel)?;

    // Ensure done is always emitted even if stream closes without message_stop
    if !done_emitted {
        // If thinking was active, signal thinking_done before final done
        if is_thinking {
            sink.emit_stream_chunk(
                stream_id,
                &StreamChunk {
                    native_turn: None,
                    content: String::new(),
                    done: false,
                    tool_calls: None,
                    input_tokens: None,
                    output_tokens: None,
                    thinking: None,
                    thinking_done: Some(true),
                    cache_creation_input_tokens: None,
                    cache_read_input_tokens: None,
                },
            );
        }
        let tc = finished_calls(&tool_calls, cut, cancel)?;
        turn.holds_calls(tc.as_ref())?;
        sink.emit_stream_chunk(
            stream_id,
            &StreamChunk {
                // Whole when `message_stop` was the last line, with no line break.
                native_turn: tc
                    .as_ref()
                    .filter(|_| turn_holds)
                    .and_then(|_| turn.claude_turn(request)),
                content: String::new(),
                done: true,
                tool_calls: tc,
                input_tokens,
                output_tokens,
                thinking: None,
                thinking_done: None,
                cache_creation_input_tokens,
                cache_read_input_tokens,
            },
        );
    }

    Ok(())
}

// Gemini streaming (streamGenerateContent)
async fn stream_gemini(
    client: &Client,
    request: &AIRequest,
    sink: &dyn EventSink,
    stream_id: &str,
    cancel: &AtomicBool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let api_key = request.api_key.as_ref().ok_or("Missing API key")?;
    // SEC-05: pass the Gemini API key in the `x-goog-api-key` header instead of
    // the URL `key=` query parameter, so it can never appear in a reflected URL
    // inside a transport-level error Display. The error sanitizer in ai.rs is a
    // defense-in-depth backstop; this removes the leak path at the source.
    let url = format!(
        "{}/models/{}:streamGenerateContent?alt=sse",
        request.base_url, request.model
    );

    let tools: Option<Vec<serde_json::Value>> = request.tools.as_ref().map(|defs| {
        vec![serde_json::json!({
            "functionDeclarations": defs.iter().map(|d| serde_json::json!({
                "name": d.name,
                "description": d.description,
                "parameters": d.parameters,
            })).collect::<Vec<_>>()
        })]
    });

    let mut gen_config = serde_json::Map::new();
    if let Some(max) = request.max_tokens {
        gen_config.insert("maxOutputTokens".to_string(), serde_json::json!(max));
    }
    if let Some(temp) = request.temperature {
        gen_config.insert("temperature".to_string(), serde_json::json!(temp));
    }
    if let Some(top_p) = request.top_p {
        gen_config.insert("topP".to_string(), serde_json::json!(top_p));
    }
    if let Some(top_k) = request.top_k {
        gen_config.insert("topK".to_string(), serde_json::json!(top_k));
    }
    if let Some(budget) = request.thinking_budget {
        if budget > 0 {
            gen_config.insert(
                "thinkingConfig".to_string(),
                serde_json::json!({
                    "thinkingBudget": budget
                }),
            );
        }
    }

    // Extract system message for systemInstruction (if not using cached content)
    let has_cache = request.cached_content.is_some();

    let mut body = serde_json::json!({
        "contents": crate::ai_native::gemini_contents(request)?,
        "generationConfig": gen_config,
    });
    if let Some(t) = &tools {
        body["tools"] = serde_json::json!(t);
    }
    // Set system_instruction as top-level field (skip if cached content provides it)
    if !has_cache {
        if let Some(sys_msg) = request.messages.iter().find(|m| m.role == "system") {
            body["systemInstruction"] = serde_json::json!({
                "parts": [{ "text": sys_msg.content }]
            });
        }
    }
    // Set cached content name if provided
    if let Some(ref cache_name) = request.cached_content {
        body["cachedContent"] = serde_json::json!(cache_name);
    }

    let answer = client
        .post(&url)
        .header("x-goog-api-key", api_key)
        .json(&body)
        .send();
    let Some(response) = unless_stopped(cancel, sink, stream_id, answer).await else {
        return Ok(());
    };
    let response = response?;
    if !response.status().is_success() {
        let status = response.status();
        let err_body =
            crate::ai::read_response_text_bounded(response, crate::ai::MAX_ERROR_BODY_BYTES)
                .await
                .unwrap_or_else(|e| e.to_string());
        let error = provider_error_text(&err_body, Some(api_key), 500);
        return Err(format!("HTTP {}: {}", status, error).into());
    }
    let mut budget =
        crate::ai::StreamReplyBudget::from_response(&response, crate::ai::MAX_STREAM_BODY_BYTES)?;
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut raw_buffer: Vec<u8> = Vec::new();
    let mut turn_parts: Vec<serde_json::Value> = Vec::new();
    let mut input_tokens: Option<u32> = None;
    let mut gemini_was_thinking = false;
    let mut ended = false;
    let mut cut = false;
    let mut output_tokens: Option<u32> = None;

    loop {
        let chunk = tokio::select! {
            biased;
            c = stream.next() => c,
            _ = wait_for_cancel(cancel) => break,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let bytes = chunk?;
        budget.add(bytes.len())?;
        raw_buffer.extend_from_slice(&bytes);
        match String::from_utf8(std::mem::take(&mut raw_buffer)) {
            Ok(s) => buffer.push_str(&s),
            Err(e) => {
                let valid_up_to = e.utf8_error().valid_up_to();
                let bytes = e.into_bytes();
                buffer.push_str(std::str::from_utf8(&bytes[..valid_up_to]).unwrap_or_default());
                raw_buffer = bytes[valid_up_to..].to_vec();
            }
        }
        if buffer.len() > MAX_BUFFER_SIZE {
            return Err("Stream buffer exceeded 50MB limit".into());
        }

        while let Some(line_end) = buffer.find('\n') {
            let line = buffer[..line_end].trim().to_string();
            buffer.drain(..=line_end);

            if line.is_empty() {
                continue;
            }

            if let Some(data) = line.strip_prefix("data: ") {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(data) {
                    ended |= gemini_finished(&parsed);
                    cut |= says_cut(&parsed["candidates"][0]["finishReason"]);
                    // Extract text parts + code execution parts
                    if let Some(parts) = parsed["candidates"][0]["content"]["parts"].as_array() {
                        turn_parts.extend(parts.iter().cloned());
                        for part in parts {
                            // Detect Gemini thinking/reasoning parts
                            let is_thought = part
                                .get("thought")
                                .and_then(|t| t.as_bool())
                                .unwrap_or(false);
                            if is_thought {
                                gemini_was_thinking = true;
                                if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                                    sink.emit_stream_chunk(
                                        stream_id,
                                        &StreamChunk {
                                            native_turn: None,
                                            content: String::new(),
                                            done: false,
                                            tool_calls: None,
                                            input_tokens: None,
                                            output_tokens: None,
                                            thinking: Some(text.to_string()),
                                            thinking_done: None,
                                            cache_creation_input_tokens: None,
                                            cache_read_input_tokens: None,
                                        },
                                    );
                                    continue; // Skip adding to regular content
                                }
                            } else if gemini_was_thinking {
                                // Transitioned from thinking to non-thinking: emit thinking_done
                                gemini_was_thinking = false;
                                sink.emit_stream_chunk(
                                    stream_id,
                                    &StreamChunk {
                                        native_turn: None,
                                        content: String::new(),
                                        done: false,
                                        tool_calls: None,
                                        input_tokens: None,
                                        output_tokens: None,
                                        thinking: None,
                                        thinking_done: Some(true),
                                        cache_creation_input_tokens: None,
                                        cache_read_input_tokens: None,
                                    },
                                );
                            }
                            if let Some(text) = part["text"].as_str() {
                                sink.emit_stream_chunk(
                                    stream_id,
                                    &StreamChunk {
                                        native_turn: None,
                                        content: text.to_string(),
                                        done: false,
                                        tool_calls: None,
                                        input_tokens: None,
                                        output_tokens: None,
                                        thinking: None,
                                        thinking_done: None,
                                        cache_creation_input_tokens: None,
                                        cache_read_input_tokens: None,
                                    },
                                );
                            }
                            // Handle executableCode parts
                            if let Some(exec_code) = part.get("executableCode") {
                                let lang = exec_code["language"]
                                    .as_str()
                                    .unwrap_or("python")
                                    .to_lowercase();
                                let code = exec_code["code"].as_str().unwrap_or("");
                                let formatted = format!("\n```{}\n{}\n```\n", lang, code);
                                sink.emit_stream_chunk(
                                    stream_id,
                                    &StreamChunk {
                                        native_turn: None,
                                        content: formatted,
                                        done: false,
                                        tool_calls: None,
                                        input_tokens: None,
                                        output_tokens: None,
                                        thinking: None,
                                        thinking_done: None,
                                        cache_creation_input_tokens: None,
                                        cache_read_input_tokens: None,
                                    },
                                );
                            }
                            // Handle codeExecutionResult parts
                            if let Some(exec_result) = part.get("codeExecutionResult") {
                                let outcome =
                                    exec_result["outcome"].as_str().unwrap_or("OUTCOME_UNKNOWN");
                                let output = exec_result["output"].as_str().unwrap_or("");
                                let formatted = format!(
                                    "\n**Execution Output** ({}):\n```\n{}\n```\n",
                                    outcome, output
                                );
                                sink.emit_stream_chunk(
                                    stream_id,
                                    &StreamChunk {
                                        native_turn: None,
                                        content: formatted,
                                        done: false,
                                        tool_calls: None,
                                        input_tokens: None,
                                        output_tokens: None,
                                        thinking: None,
                                        thinking_done: None,
                                        cache_creation_input_tokens: None,
                                        cache_read_input_tokens: None,
                                    },
                                );
                            }
                        }
                    }
                    // Usage metadata
                    if let Some(usage) = parsed.get("usageMetadata") {
                        input_tokens = usage["promptTokenCount"].as_u64().map(|v| v as u32);
                        output_tokens = usage["candidatesTokenCount"].as_u64().map(|v| v as u32);
                    }
                }
            }
        }
    }

    // Process remaining buffer data after stream closes
    if !buffer.trim().is_empty() {
        let line = buffer.trim().to_string();
        if let Some(data) = line.strip_prefix("data: ") {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(data) {
                ended |= gemini_finished(&parsed);
                cut |= says_cut(&parsed["candidates"][0]["finishReason"]);
                if let Some(parts) = parsed["candidates"][0]["content"]["parts"].as_array() {
                    turn_parts.extend(parts.iter().cloned());
                    for part in parts {
                        // Detect Gemini thinking/reasoning parts
                        if let Some(thought) = part.get("thought").and_then(|t| t.as_bool()) {
                            if thought {
                                if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                                    sink.emit_stream_chunk(
                                        stream_id,
                                        &StreamChunk {
                                            native_turn: None,
                                            content: String::new(),
                                            done: false,
                                            tool_calls: None,
                                            input_tokens: None,
                                            output_tokens: None,
                                            thinking: Some(text.to_string()),
                                            thinking_done: None,
                                            cache_creation_input_tokens: None,
                                            cache_read_input_tokens: None,
                                        },
                                    );
                                    continue;
                                }
                            }
                        }
                        if let Some(text) = part["text"].as_str() {
                            sink.emit_stream_chunk(
                                stream_id,
                                &StreamChunk {
                                    native_turn: None,
                                    content: text.to_string(),
                                    done: false,
                                    tool_calls: None,
                                    input_tokens: None,
                                    output_tokens: None,
                                    thinking: None,
                                    thinking_done: None,
                                    cache_creation_input_tokens: None,
                                    cache_read_input_tokens: None,
                                },
                            );
                        }
                        // Handle executableCode parts (remaining buffer)
                        if let Some(exec_code) = part.get("executableCode") {
                            let lang = exec_code["language"]
                                .as_str()
                                .unwrap_or("python")
                                .to_lowercase();
                            let code = exec_code["code"].as_str().unwrap_or("");
                            let formatted = format!("\n```{}\n{}\n```\n", lang, code);
                            sink.emit_stream_chunk(
                                stream_id,
                                &StreamChunk {
                                    native_turn: None,
                                    content: formatted,
                                    done: false,
                                    tool_calls: None,
                                    input_tokens: None,
                                    output_tokens: None,
                                    thinking: None,
                                    thinking_done: None,
                                    cache_creation_input_tokens: None,
                                    cache_read_input_tokens: None,
                                },
                            );
                        }
                        // Handle codeExecutionResult parts (remaining buffer)
                        if let Some(exec_result) = part.get("codeExecutionResult") {
                            let outcome =
                                exec_result["outcome"].as_str().unwrap_or("OUTCOME_UNKNOWN");
                            let output = exec_result["output"].as_str().unwrap_or("");
                            let formatted = format!(
                                "\n**Execution Output** ({}):\n```\n{}\n```\n",
                                outcome, output
                            );
                            sink.emit_stream_chunk(
                                stream_id,
                                &StreamChunk {
                                    native_turn: None,
                                    content: formatted,
                                    done: false,
                                    tool_calls: None,
                                    input_tokens: None,
                                    output_tokens: None,
                                    thinking: None,
                                    thinking_done: None,
                                    cache_creation_input_tokens: None,
                                    cache_read_input_tokens: None,
                                },
                            );
                        }
                    }
                }
                if let Some(usage) = parsed.get("usageMetadata") {
                    input_tokens = usage["promptTokenCount"].as_u64().map(|v| v as u32);
                    output_tokens = usage["candidatesTokenCount"].as_u64().map(|v| v as u32);
                }
            }
        }
    }

    reply_end(ended, cancel)?;
    let (tool_calls, native_turn) = crate::ai_native::gemini_turn(request, turn_parts);
    let tool_calls = crate::ai_native::uncut_calls(cut, tool_calls)?;
    // Final done event (always emitted for Gemini)
    sink.emit_stream_chunk(
        stream_id,
        &StreamChunk {
            native_turn,
            content: String::new(),
            done: true,
            tool_calls,
            input_tokens,
            output_tokens,
            thinking: None,
            thinking_done: None,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
        },
    );

    Ok(())
}

/// One line of Ollama's answer. The calls and their turn go out with the last.
fn ollama_chunk(
    line: &serde_json::Value,
    turn: &mut crate::ai_native::OllamaTurn,
    request: &AIRequest,
) -> Result<StreamChunk, String> {
    let done = line["done"].as_bool().unwrap_or(false);
    let text = |field: &str| line["message"][field].as_str().unwrap_or("").to_string();
    let count = |field: &str| line[field].as_u64().filter(|_| done).map(|n| n as u32);
    turn.add(&line["message"]);
    let (tool_calls, native_turn) = if done {
        turn.finish(request)
    } else {
        (None, None)
    };
    let tool_calls = crate::ai_native::uncut_calls(says_cut(&line["done_reason"]), tool_calls)?;
    Ok(StreamChunk {
        native_turn,
        content: text("content"),
        done,
        tool_calls,
        input_tokens: count("prompt_eval_count"),
        output_tokens: count("eval_count"),
        thinking: Some(text("thinking")).filter(|text| !text.is_empty()),
        thinking_done: None,
        cache_creation_input_tokens: None,
        cache_read_input_tokens: None,
    })
}

// Ollama streaming (/api/chat with stream:true, NDJSON)
async fn stream_ollama(
    client: &Client,
    request: &AIRequest,
    sink: &dyn EventSink,
    stream_id: &str,
    cancel: &AtomicBool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let answer = crate::ai_ollama::send(client, request, true);
    let Some(answer) = unless_stopped(cancel, sink, stream_id, answer).await else {
        return Ok(());
    };
    let (response, refused) = answer?;
    if refused {
        sink.emit_app_control(TOOLS_REFUSED, &serde_json::json!({"model": request.model}));
    }
    let mut turn = crate::ai_native::OllamaTurn::default();
    let mut budget =
        crate::ai::StreamReplyBudget::from_response(&response, crate::ai::MAX_STREAM_BODY_BYTES)?;
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut raw_buffer: Vec<u8> = Vec::new();
    let mut done_emitted = false;

    loop {
        let chunk = tokio::select! {
            biased;
            c = stream.next() => c,
            _ = wait_for_cancel(cancel) => break,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let bytes = chunk?;
        budget.add(bytes.len())?;
        raw_buffer.extend_from_slice(&bytes);
        match String::from_utf8(std::mem::take(&mut raw_buffer)) {
            Ok(s) => buffer.push_str(&s),
            Err(e) => {
                let valid_up_to = e.utf8_error().valid_up_to();
                let bytes = e.into_bytes();
                buffer.push_str(std::str::from_utf8(&bytes[..valid_up_to]).unwrap_or_default());
                raw_buffer = bytes[valid_up_to..].to_vec();
            }
        }
        if buffer.len() > MAX_BUFFER_SIZE {
            return Err("Stream buffer exceeded 50MB limit".into());
        }

        while let Some(line_end) = buffer.find('\n') {
            let line = buffer[..line_end].trim().to_string();
            buffer.drain(..=line_end);

            if line.is_empty() {
                continue;
            }

            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&line) {
                let chunk = ollama_chunk(&parsed, &mut turn, request)?;
                done_emitted |= chunk.done;
                sink.emit_stream_chunk(stream_id, &chunk);
            }
        }
    }

    // Process remaining buffer data after stream closes
    if !buffer.trim().is_empty() {
        let line = buffer.trim().to_string();
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&line) {
            let chunk = ollama_chunk(&parsed, &mut turn, request)?;
            done_emitted |= chunk.done;
            sink.emit_stream_chunk(stream_id, &chunk);
        }
    }

    reply_end(done_emitted, cancel)?;

    // Ensure done is always emitted even if stream closes prematurely
    if !done_emitted {
        sink.emit_stream_chunk(
            stream_id,
            &StreamChunk {
                native_turn: None,
                content: String::new(),
                done: true,
                tool_calls: None,
                input_tokens: None,
                output_tokens: None,
                thinking: None,
                thinking_done: None,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
            },
        );
    }

    Ok(())
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[cfg(test)]
mod reply_size_limit_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Default)]
    struct Errors(Mutex<Vec<String>>);

    impl EventSink for Errors {
        fn emit_stream_chunk(&self, _: &str, chunk: &StreamChunk) {
            if chunk.done {
                self.0.lock().unwrap().push(chunk.content.clone());
            }
        }
        fn emit_tool_progress(&self, _: &crate::ai_core::ToolProgress) {}
        fn emit_app_control(&self, _: &str, _: &serde_json::Value) {}
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<String> {
        let mut raw = Vec::new();
        let mut part = [0u8; 8192];
        let header_end = loop {
            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            let read = socket.read(&mut part).await.unwrap_or(0);
            if read == 0 {
                return None;
            }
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
            if read == 0 {
                break;
            }
            raw.extend_from_slice(&part[..read]);
        }
        Some(head)
    }

    /// Streams `piece` in a loop after the 200 response headers, stopping only
    /// when the client closes the connection. Ollama's context probes get a
    /// small `{}` answer first. Returns (body bytes sent, closed by client).
    async fn endless_body_server(
        head: String,
        piece: Vec<u8>,
    ) -> (String, tokio::task::JoinHandle<(usize, bool)>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let Some(request) = read_request(&mut socket).await else {
                    continue;
                };
                if request.starts_with("POST /api/show ")
                    || request.starts_with("GET /api/ps ")
                    || request.starts_with("POST /api/ps ")
                {
                    let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = socket.write_all(ok.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    continue;
                }
                if socket.write_all(head.as_bytes()).await.is_err() {
                    return (0, true);
                }
                let mut sent = 0usize;
                let mut closed_by_client = false;
                {
                    let send_loop = async {
                        loop {
                            if socket.write_all(&piece).await.is_err() {
                                closed_by_client = true;
                                break;
                            }
                            sent += piece.len();
                            if sent > 512 * 1024 * 1024 {
                                break;
                            }
                        }
                    };
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_secs(15), send_loop).await;
                }
                let _ = socket.shutdown().await;
                return (sent, closed_by_client);
            }
        });
        (format!("http://{address}"), server)
    }

    fn stream_request(
        provider: &str,
        model: &str,
        base_url: String,
        use_responses_api: bool,
    ) -> AIRequest {
        serde_json::from_value(serde_json::json!({
            "provider_type": provider, "model": model, "base_url": base_url,
            "api_key": "fixture-key",
            "messages": [{"role": "user", "content": "hello"}],
            "use_responses_api": use_responses_api
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn an_endless_sse_line_without_newline_is_refused_while_arriving() {
        let piece = vec![b'a'; 32 * 1024];
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                .to_string();
        let (base, server) = endless_body_server(head, piece).await;
        let sink = Errors::default();
        let request = stream_request("custom", "m", base, false);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            ai_chat_stream_with_sink(&sink, request, "limit-no-newline"),
        )
        .await
        .expect("line cap must stop an endless line without waiting for EOF");
        let error = result.expect_err("endless line must fail");
        assert!(error.contains("exceeded 50MB limit"), "{error}");
        let (sent, closed_by_client) = server.await.unwrap();
        assert!(
            closed_by_client,
            "client kept reading the endless line ({sent} bytes)"
        );
    }

    #[tokio::test]
    async fn endless_short_sse_and_ndjson_lines_are_refused_at_the_total_reply_cap() {
        // Non-data SSE comments and non-JSON NDJSON lines are skipped without
        // touching turn accumulators, so only the total wire cap stops them.
        let line = format!(": keepalive {}\n\n", "k".repeat(2048));
        let mut piece = Vec::new();
        while piece.len() < 32 * 1024 {
            piece.extend_from_slice(line.as_bytes());
        }
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                .to_string();
        let cases = [
            ("custom", "m", false),
            ("openai", "gpt-4o", true),
            ("anthropic", "fixture", false),
            ("google", "fixture", false),
            ("ollama", "m", false),
            ("openrouter", "fixture", false),
        ];
        for (provider, model, responses) in cases {
            let (base, server) = endless_body_server(head.clone(), piece.clone()).await;
            let sink = Errors::default();
            let request = stream_request(provider, model, base, responses);
            let id = format!("limit-total-{provider}");
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                ai_chat_stream_with_sink(&sink, request, &id),
            )
            .await
            .unwrap_or_else(|_| panic!("{provider}: total stream cap never fired"))
            .expect_err("endless stream must fail");
            assert!(
                result.contains("exceeded the maximum allowed size"),
                "{provider}: {result}"
            );
            let (sent, closed_by_client) = server.await.unwrap();
            assert!(
                closed_by_client && sent >= crate::ai::MAX_STREAM_BODY_BYTES,
                "{provider}: sent={sent} closed_by_client={closed_by_client}"
            );
        }
    }

    #[tokio::test]
    async fn a_streaming_error_body_over_the_cap_reports_the_size_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let head = format!(
            "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            crate::ai::MAX_ERROR_BODY_BYTES + 1
        );
        // Headers only: never write body bytes, close when the client gives up.
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut socket).await;
            socket.write_all(head.as_bytes()).await.unwrap();
            let mut buf = [0u8; 256];
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {}
            })
            .await
            .expect("peer closed the connection before the fixture close deadline");
        });

        let sink = Errors::default();
        let request = stream_request("custom", "m", format!("http://{address}"), false);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ai_chat_stream_with_sink(&sink, request, "limit-error-body"),
        )
        .await
        .expect("oversized error body must be refused without reading it")
        .expect_err("oversized error body must fail the stream");
        assert!(
            result.contains("exceeded the maximum allowed size"),
            "{result}"
        );
        assert!(result.contains("502"), "{result}");
        tokio::time::timeout(std::time::Duration::from_secs(10), server)
            .await
            .expect("server task finished before the outer join deadline")
            .unwrap();
        let done = sink.0.into_inner().unwrap();
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(
            done[0].contains("exceeded the maximum allowed size"),
            "{done:?}"
        );
    }

    /// Advertises an over-cap successful stream `Content-Length` and never
    /// writes body bytes, holding the socket open until the client closes.
    async fn oversized_declared_stream_server(
        declared_length: usize,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let Some(request) = read_request(&mut socket).await else {
                    continue;
                };
                if request.starts_with("POST /api/show ") || request.starts_with("GET /api/ps ") {
                    let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = socket.write_all(ok.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    continue;
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {declared_length}\r\nConnection: close\r\n\r\n"
                );
                if socket.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                let mut buf = [0u8; 256];
                tokio::time::timeout(std::time::Duration::from_secs(3), async {
                    while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {}
                })
                .await
                .expect("peer closed the connection before the fixture close deadline");
                return;
            }
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn an_over_cap_declared_stream_length_is_refused_from_headers_before_reading() {
        let cases = [
            ("custom", "m", false),
            ("openai", "gpt-4o", true),
            ("anthropic", "fixture", false),
            ("google", "fixture", false),
            ("ollama", "m", false),
            ("openrouter", "fixture", false),
        ];
        for (provider, model, responses) in cases {
            let (base, server) =
                oversized_declared_stream_server(crate::ai::MAX_STREAM_BODY_BYTES + 1).await;
            let sink = Errors::default();
            let request = stream_request(provider, model, base, responses);
            let id = format!("limit-head-{provider}");
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                ai_chat_stream_with_sink(&sink, request, &id),
            )
            .await
            .unwrap_or_else(|_| {
                panic!("{provider}: oversized Content-Length was not refused from headers")
            })
            .expect_err("oversized declared stream must fail");
            assert!(
                result.contains("exceeded the maximum allowed size"),
                "{provider}: {result}"
            );
            // Outer join deadline 10s exceeds the fixture close deadline 3s.
            tokio::time::timeout(std::time::Duration::from_secs(10), server)
                .await
                .expect("server finished within outer join deadline")
                .unwrap();
        }
    }
}
