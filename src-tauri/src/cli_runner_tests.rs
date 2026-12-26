// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use super::*;
use ftp_client_gui_lib::ai_core::EventSink;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn config(base_url: String) -> AgentConfig {
    AgentConfig {
        provider_name: "nvidia".into(),
        provider_type: ftp_client_gui_lib::ai::AIProviderType::Nvidia,
        model: "nvidia/nemotron-3-ultra-550b-a55b".into(),
        api_key: "local-fixture".into(),
        base_url,
        system: "Scripted local fixture".into(),
        approve_level: 0,
        max_steps: 3,
        plan_only: false,
        max_tokens: 4096,
        context_tokens: None,
        token_limit: None,
        usage: Arc::new(Mutex::new(AgentUsage::default())),
        tools_refused: AtomicBool::new(false),
        tools_warned: AtomicBool::new(false),
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Value {
    read_request_with_head(socket).await.1
}

/// The request's head (request line and headers, as sent) and its body.
async fn read_request_with_head(socket: &mut tokio::net::TcpStream) -> (String, Value) {
    let mut bytes = vec![];
    let end = loop {
        let mut buf = [0; 4096];
        let n = socket.read(&mut buf).await.unwrap();
        assert_ne!(n, 0);
        bytes.extend_from_slice(&buf[..n]);
        if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break index + 4;
        }
        assert!(bytes.len() < 1_048_576);
    };
    let headers = std::str::from_utf8(&bytes[..end]).unwrap().to_string();
    let length: usize = headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0);
    if length == 0 {
        return (headers, Value::Null);
    }
    while bytes.len() < end + length {
        let mut buf = [0; 4096];
        let n = socket.read(&mut buf).await.unwrap();
        assert_ne!(n, 0);
        bytes.extend_from_slice(&buf[..n]);
    }
    (
        headers,
        serde_json::from_slice(&bytes[end..end + length]).unwrap(),
    )
}

async fn respond(socket: &mut tokio::net::TcpStream, status: &str, body: &str) {
    let response = format!("HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    socket.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn cli_runner_replays_denied_tool_and_accounts_real_stream_usage() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = config(format!("http://{}", listener.local_addr().unwrap()));
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            assert_eq!(request["stream"], true);
            assert!(request["tools"].as_array().unwrap().len() > 4);
            let call = json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{
                "index":0,"id":"fixture-call-A","type":"function",
                "function":{"name":"local_read","arguments":"{\"path\":\"/never-open\"}"}
            }]}}]});
            let done = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":2}});
            respond(&mut socket, "200 OK", &format!("data: {call}\n\ndata: {done}\n\ndata: [DONE]\n\n")).await;
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let messages = request["messages"].as_array().unwrap();
            assert_eq!(messages[2]["tool_calls"][0]["id"], "fixture-call-A");
            assert_eq!(messages[3]["tool_call_id"], "fixture-call-A");
            assert_eq!(messages[3]["content"], "Tool call denied by user.");
            let done = json!({"choices":[{"delta":{"role":"assistant","content":"Denied safely."},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":3}});
            respond(&mut socket, "200 OK", &format!("data: {done}\n\ndata: [DONE]\n\n")).await;
        };
        let mut messages = vec![serde_json::from_value(json!({"role":"user","content":"fixture"})).unwrap()];
        let (result, ()) = tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server);
        assert_eq!(result.unwrap(), "Denied safely.");
        assert_eq!(messages.len(), 3);
        let usage = cfg.usage.lock().unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens, usage.total_tokens), (30, 5, 35));
    }).await.unwrap();
}

/// The next model request. Ollama is asked about its context window first.
async fn next_model_request(listener: &tokio::net::TcpListener) -> (tokio::net::TcpStream, Value) {
    loop {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (head, body) = read_request_with_head(&mut socket).await;
        if head.starts_with("GET /api/ps") || head.starts_with("POST /api/show") {
            respond(&mut socket, "200 OK", "{}").await;
            continue;
        }
        return (socket, body);
    }
}

/// The streaming adapters outside the native contracts, through the real loop:
/// the second request has to pair the result with its call in each dialect.
#[tokio::test]
async fn cli_runner_returns_a_tool_result_in_each_streaming_dialect() {
    use ftp_client_gui_lib::ai::AIProviderType;
    let chat_call = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-A","type":"function",
        "function":{"name":"local_read","arguments":"{\"path\":\"/never-open\"}"}}]}}]});
    let gemini_call = json!({"candidates":[{"content":{"role":"model","parts":[{"thoughtSignature":"opaque",
        "functionCall":{"name":"local_read","args":{"path":"/never-open"}}}]},"finishReason":"STOP"}]});
    let cases = [
        (
            AIProviderType::Mistral,
            "fixture",
            format!("data: {chat_call}\n\ndata: [DONE]\n\n"),
            format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices":[{"delta":{"content":"ok"}}]})),
        ),
        (
            AIProviderType::Google,
            "fixture",
            format!("data: {gemini_call}\n\n"),
            format!("data: {}\n\n", json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]})),
        ),
        (
            AIProviderType::Anthropic,
            "claude-sonnet-4-6",
            [
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call-A","name":"local_read"}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"/never-open\"}"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_stop"}),
            ]
            .map(|event| format!("data: {event}\n\n"))
            .concat(),
            [
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
                json!({"type":"message_stop"}),
            ]
            .map(|event| format!("data: {event}\n\n"))
            .concat(),
        ),
        (
            AIProviderType::Ollama,
            "fixture",
            [
                json!({"message":{"content":"","tool_calls":[{"id":"call-A","function":{"index":0,
                    "name":"local_read","arguments":{"path":"/never-open"}}}]},"done":false}),
                json!({"message":{"content":""},"done":true}),
            ]
            .map(|line| format!("{line}\n"))
            .concat(),
            format!("{}\n", json!({"message":{"content":"ok"},"done":true})),
        ),
    ];
    for (provider, model, call, answer) in cases {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = AgentConfig {
            provider_type: provider.clone(),
            model: model.into(),
            ..config(format!("http://{}", listener.local_addr().unwrap()))
        };
        let server = async {
            let (mut socket, _) = next_model_request(&listener).await;
            respond(&mut socket, "200 OK", &call).await;
            let (mut socket, request) = next_model_request(&listener).await;
            respond(&mut socket, "200 OK", &answer).await;
            request
        };
        let mut messages =
            vec![serde_json::from_value(json!({"role":"user","content":"fixture"})).unwrap()];
        let (result, request) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), "ok", "{provider:?}");
        let denied = "Tool call denied by user.";
        match provider {
            AIProviderType::Google => assert_eq!(
                request["contents"].as_array().unwrap()[1..],
                [
                    json!({"role":"model","parts":[{"thoughtSignature":"opaque",
                        "functionCall":{"name":"local_read","args":{"path":"/never-open"}}}]}),
                    json!({"role":"user","parts":[{"functionResponse":
                        {"name":"local_read","response":{"result":denied}}}]})
                ]
            ),
            AIProviderType::Anthropic => {
                assert_eq!(request["messages"][1]["content"][0]["id"], "call-A");
                assert_eq!(request["messages"][2]["role"], "user");
                let block = &request["messages"][2]["content"][0];
                assert_eq!(block["tool_use_id"], "call-A");
                assert_eq!(block["content"], denied);
            }
            AIProviderType::Ollama => assert_eq!(
                request["messages"].as_array().unwrap()[2..],
                [
                    json!({"role":"assistant","content":"","tool_calls":[{"id":"call-A","function":
                        {"index":0,"name":"local_read","arguments":{"path":"/never-open"}}}]}),
                    json!({"role":"tool","tool_name":"local_read","content":denied})
                ]
            ),
            _ => {
                assert_eq!(request["messages"][2]["tool_calls"][0]["id"], "call-A");
                assert_eq!(request["messages"][3]["tool_call_id"], "call-A");
                assert_eq!(request["messages"][3]["content"], denied);
            }
        }
    }
}

/// A model without tools answers all the same, and the run says so.
#[tokio::test]
async fn cli_runner_says_when_the_model_refused_the_tools() {
    for refuses in [true, false] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = AgentConfig {
            provider_type: ftp_client_gui_lib::ai::AIProviderType::Ollama,
            model: "fixture".into(),
            ..config(format!("http://{}", listener.local_addr().unwrap()))
        };
        let server = async {
            let (mut socket, _) = next_model_request(&listener).await;
            if refuses {
                let error = json!({"error":"fixture does not support tools"}).to_string();
                respond(&mut socket, "400 Bad Request", &error).await;
                socket = next_model_request(&listener).await.0;
            }
            let answer = json!({"message":{"content":"ok"},"done":true});
            respond(&mut socket, "200 OK", &format!("{answer}\n")).await;
        };
        let mut messages =
            vec![serde_json::from_value(json!({"role":"user","content":"fixture"})).unwrap()];
        let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server)
        })
        .await
        .unwrap();
        let refused = cfg.tools_refused.load(Ordering::Relaxed);
        assert_eq!(refused, refuses);
        let mut out = Vec::new();
        let code = report_agent_oneshot(&mut out, outcome, OutputFormat::Json, true, refused);
        assert_eq!(code, 0);
        let status: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(status["response"], "ok");
        assert_eq!(status["tools_refused"], refuses);
    }
}

/// `agent/chat` says it too, of the run that just ended and not of an earlier one.
#[tokio::test]
async fn an_agent_chat_says_when_its_own_run_had_no_tools() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = AgentConfig {
        provider_type: ftp_client_gui_lib::ai::AIProviderType::Ollama,
        model: "fixture".into(),
        ..config(format!("http://{}", listener.local_addr().unwrap()))
    };
    let mut messages = Vec::new();
    for refuses in [true, false, true] {
        let server = async {
            let (mut socket, _) = next_model_request(&listener).await;
            if refuses {
                let error = json!({"error":"fixture does not support tools"}).to_string();
                respond(&mut socket, "400 Bad Request", &error).await;
                socket = next_model_request(&listener).await.0;
            }
            let answer = json!({"message":{"content":"ok"},"done":true});
            respond(&mut socket, "200 OK", &format!("{answer}\n")).await;
        };
        messages.push(serde_json::from_value(json!({"role":"user","content":"fixture"})).unwrap());
        let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server)
        })
        .await
        .unwrap();
        assert_eq!(
            agent_chat_result(&cfg, &outcome.unwrap(), 2),
            json!({"status":"ok","response":"ok","messages":2,"tools_refused":refuses})
        );
    }
}

fn usage_response(
    input: u32,
    output: u32,
    tokens_used: Option<u32>,
    cache_write: Option<u32>,
    cache_read: Option<u32>,
) -> ftp_client_gui_lib::ai::AIResponse {
    ftp_client_gui_lib::ai::AIResponse {
        native_turn: None,
        content: String::new(),
        model: "fixture".into(),
        tokens_used,
        input_tokens: Some(input),
        output_tokens: Some(output),
        finish_reason: Some("stop".into()),
        tool_calls: None,
        cache_creation_input_tokens: cache_write,
        cache_read_input_tokens: cache_read,
    }
}

#[test]
fn cli_usage_counts_the_prompt_cache_and_the_token_limit_is_exact() {
    let mut usage = AgentUsage::default();
    // Anthropic: prompt-cache writes and reads come apart from input_tokens,
    // and tokens_used is input plus output only.
    usage.add(&usage_response(100, 20, Some(120), Some(30), Some(700)));
    // A provider that reports no cache and no total.
    usage.add(&usage_response(5, 1, None, None, None));
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_write_tokens,
            usage.cache_read_tokens,
            usage.total_tokens
        ),
        (105, 21, 30, 700, 856)
    );
    assert!(usage.check_limit(None).is_ok());
    assert!(usage.check_limit(Some(856)).is_ok());
    let error = usage.check_limit(Some(855)).unwrap_err();
    assert!(error.contains("Token limit exceeded: 856 > 855"), "{error}");
}

#[tokio::test]
async fn cli_token_limit_stops_the_agent_once_the_count_passes_it() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config(format!("http://{}", listener.local_addr().unwrap()));
        cfg.token_limit = Some(40);
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut socket).await;
            let done = json!({"choices":[{"delta":{"role":"assistant","content":"Over the limit."},"finish_reason":"stop"}],"usage":{"prompt_tokens":40,"completion_tokens":5}});
            respond(&mut socket, "200 OK", &format!("data: {done}\n\ndata: [DONE]\n\n")).await;
        };
        let mut messages = vec![serde_json::from_value(json!({"role":"user","content":"fixture"})).unwrap()];
        let (result, ()) = tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("Token limit exceeded: 45 > 40"), "{error}");
    }).await.unwrap();
}

/// L16 (4.2.1 review): the GUI trims an API key before a request (#912), the
/// CLI agent sent the key as the environment or the vault held it. A key
/// saved with a trailing newline worked in the app and failed in
/// `aeroftp-cli agent`: a newline cannot go in a header at all.
#[tokio::test]
async fn cli_agent_sends_the_api_key_trimmed() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config(format!("http://{}", listener.local_addr().unwrap()));
    cfg.api_key = "  local-fixture \n".into();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (head, _) = read_request_with_head(&mut socket).await;
        let done = json!({"choices":[{"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]});
        respond(
            &mut socket,
            "200 OK",
            &format!("data: {done}\n\ndata: [DONE]\n\n"),
        )
        .await;
        head
    });
    let mut messages =
        vec![serde_json::from_value(json!({"role":"user","content":"fixture"})).unwrap()];
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        agent_tool_loop(&cfg, &mut messages, false),
    )
    .await
    .expect("the agent run did not end");
    match result {
        Ok(text) => assert_eq!(text, "ok"),
        Err(e) => panic!("the request was not sent: {e}"),
    }
    let head = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("the fixture got no request")
        .unwrap();
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer local-fixture\r\n"),
        "{head}"
    );
}

/// Every reply of the agent was cut at 4096 tokens, whatever the model allows.
/// The limit asked for is the one of the model, less the prompt when both do
/// not fit in the context window.
#[tokio::test]
async fn cli_agent_asks_for_the_max_tokens_of_the_model() {
    let ask = |context_tokens: Option<u32>| async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config(format!("http://{}", listener.local_addr().unwrap()));
        cfg.max_tokens = 100_000;
        cfg.context_tokens = context_tokens;
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let done = json!({"choices":[{"delta":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]});
            respond(
                &mut socket,
                "200 OK",
                &format!("data: {done}\n\ndata: [DONE]\n\n"),
            )
            .await;
            request
        };
        let prompt = "x".repeat(90_000);
        let mut messages =
            vec![serde_json::from_value(json!({"role":"user","content":prompt})).unwrap()];
        let (result, request) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server)
        })
        .await
        .expect("setup: the agent run did not end");
        assert_eq!(result.unwrap(), "ok", "setup: the fixture answered");
        ["max_tokens", "max_completion_tokens"]
            .iter()
            .find_map(|field| request[*field].as_u64())
            .expect("the request has no limit")
    };
    assert_eq!(ask(None).await, 100_000, "the limit of the model");
    let beside_the_prompt = ask(Some(100_000)).await;
    assert!(
        (4096..=70_000).contains(&beside_the_prompt),
        "no room left for the prompt: {beside_the_prompt}"
    );
}

#[tokio::test]
async fn cli_runner_surfaces_http_failure_without_publishing_history() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = config(format!("http://{}", listener.local_addr().unwrap()));
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            respond(&mut socket, "429 Too Many Requests", "fixture rate limit").await;
        };
        let mut messages = vec![];
        let (result, ()) = tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server);
        assert!(result.unwrap_err().to_string().contains("429"));
        assert!(messages.is_empty());
    })
    .await
    .unwrap();
}

#[test]
fn cli_sink_discards_post_cancel_chunks() {
    let cancel = tokio_util::sync::CancellationToken::new();
    let streamed = Arc::new(Mutex::new(String::new()));
    let sink = CollectingCliSink::new(false, cancel.clone(), streamed.clone());
    let mut chunk = ftp_client_gui_lib::ai_stream::StreamChunk {
        native_turn: None,
        content: "before".into(),
        done: false,
        tool_calls: None,
        input_tokens: None,
        output_tokens: None,
        thinking: None,
        thinking_done: None,
        cache_creation_input_tokens: None,
        cache_read_input_tokens: None,
    };
    sink.emit_stream_chunk("fixture", &chunk);
    cancel.cancel();
    chunk.content = "late".into();
    chunk.done = true;
    sink.emit_stream_chunk("fixture", &chunk);
    assert_eq!(sink.into_response("fixture").content, "before");
    assert_eq!(*streamed.lock().unwrap(), "before");
}

#[tokio::test]
async fn cli_failed_continuation_keeps_pairing_for_next_prompt() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = config(format!("http://{}", listener.local_addr().unwrap()));
        let server = async {
            for step in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                if step == 0 {
                    let call = json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{
                        "index":0,"id":"effect-A","type":"function",
                        "function":{"name":"local_read","arguments":"{}"}
                    }]},"finish_reason":"tool_calls"}]});
                    respond(&mut socket, "200 OK", &format!("data: {call}\n\ndata: [DONE]\n\n")).await;
                } else if step == 1 {
                    respond(&mut socket, "503 Service Unavailable", "fixture continuation failure").await;
                } else {
                    let messages = request["messages"].as_array().unwrap();
                    assert_eq!(messages[2]["tool_calls"][0]["id"], "effect-A");
                    assert_eq!(messages[3]["tool_call_id"], "effect-A");
                    assert_eq!(messages[4]["role"], "user");
                    let done = json!({"choices":[{"delta":{"role":"assistant","content":"Recovered."},"finish_reason":"stop"}]});
                    respond(&mut socket, "200 OK", &format!("data: {done}\n\ndata: [DONE]\n\n")).await;
                }
            }
        };
        let client = async {
            let mut messages = vec![serde_json::from_value(json!({"role":"user","content":"first"})).unwrap()];
            let error = agent_tool_loop(&cfg, &mut messages, false).await.unwrap_err().to_string();
            assert!(error.contains("503"), "{error}");
            agent_failed_turn(&mut messages, 0);
            assert_eq!(messages.len(), 3);
            messages.push(serde_json::from_value(json!({"role":"user","content":"next"})).unwrap());
            assert_eq!(agent_tool_loop(&cfg, &mut messages, false).await.unwrap(), "Recovered.");
        };
        tokio::join!(client, server);
    }).await.unwrap();
}

#[test]
fn cli_history_cleanup_keeps_whole_turns() {
    let msg =
        |role: &str| serde_json::from_value(json!({"role": role, "content":"fixture"})).unwrap();
    let mut history = vec![msg("user")];
    agent_failed_turn(&mut history, 0);
    assert!(history.is_empty());
    let mut history = vec![
        msg("user"),
        msg("assistant"),
        msg("tool"),
        msg("user"),
        msg("assistant"),
    ];
    agent_failed_turn(&mut history, 3);
    assert_eq!(history.len(), 5);
    agent_trim_history(&mut history, 3);
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, "user");
}

#[tokio::test]
async fn cli_interrupted_run_prints_partial_text_and_exits_130() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = config(format!("http://{}", listener.local_addr().unwrap()));
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            let partial = json!({"choices":[{"delta":{"role":"assistant","content":"Partial answer"},"finish_reason":null}]});
            // A close-delimited event stream that never finishes on its own.
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            socket.write_all(format!("{head}data: {partial}\n\n").as_bytes()).await.unwrap();
            // Hold the connection until the cancelled client drops it.
            let _ = socket.read(&mut [0u8; 1]).await;
        };
        let client = async {
            let cancel = tokio_util::sync::CancellationToken::new();
            let mut messages = vec![serde_json::from_value(json!({"role":"user","content":"fixture"})).unwrap()];
            let adapter = CliRunnerAdapter { cfg: &cfg, is_tty: false, streamed: Arc::default() };
            // Interrupt once the partial text has reached the sink, not after a guess.
            let interrupt = async {
                while adapter.streamed.lock().unwrap().as_str() != "Partial answer" {
                    tokio::task::yield_now().await;
                }
                cancel.cancel();
            };
            let (outcome, ()) = tokio::join!(agent_run(&adapter, &mut messages, &cancel), interrupt);
            let mut out = Vec::new();
            let code = report_agent_oneshot(&mut out, outcome, OutputFormat::Text, true, false);
            assert_eq!(code, 130, "Ctrl-C is exit code 130 (Interrupted)");
            assert_eq!(String::from_utf8(out).unwrap(), "Partial answer\n");
        };
        tokio::join!(client, server);
    })
    .await
    .unwrap();
}

#[test]
fn cli_tool_results_are_capped_at_a_char_boundary() {
    // A two-byte character straddles byte 8192.
    let result = format!("{}é{}", "a".repeat(8191), "b".repeat(20_000));
    let capped = cap_tool_result(result.clone());
    assert!(capped.len() < 8300, "not capped: {} bytes", capped.len());
    assert!(capped.starts_with(&"a".repeat(8191)));
    assert!(capped.ends_with(&format!("... [truncated, {} bytes total]", result.len())));
    assert_eq!(cap_tool_result("short é".into()), "short é");
}

#[test]
fn cli_history_trim_falls_back_to_the_latest_user_turn() {
    let msg =
        |role: &str| serde_json::from_value(json!({"role": role, "content":"fixture"})).unwrap();
    // One turn with many tool steps: no user message among the last three.
    let mut history = vec![msg("user"), msg("assistant"), msg("user")];
    for _ in 0..4 {
        history.push(msg("assistant"));
        history.push(msg("tool"));
    }
    agent_trim_history(&mut history, 3);
    assert_eq!(history.len(), 9);
    assert_eq!(history[0].role, "user");
    // Already starting at the latest user message: nothing more to drop.
    agent_trim_history(&mut history, 3);
    assert_eq!(history.len(), 9);
}

#[tokio::test]
async fn cli_tty_step_limit_returns_failure_after_streamed_answer() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config(format!("http://{}", listener.local_addr().unwrap()));cfg.max_steps = 1;
        let server = async {
            for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();read_request(&mut socket).await;
            let response = json!({"choices":[{"delta":{"role":"assistant","content":"Partial streamed answer","tool_calls":[{
                "index":0,"id":"limit-call","type":"function","function":{"name":"local_read","arguments":"{\"path\":\"/never-open\"}"}
            }]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":2}});
            respond(&mut socket,"200 OK",&format!("data: {response}\n\ndata: [DONE]\n\n")).await;
            }
        };
        let client = async {
            let adapter = CliRunnerAdapter { cfg: &cfg, is_tty: true, streamed: Arc::default() };
            let mut messages = vec![serde_json::from_value(json!({"role":"user","content":"fixture"})).unwrap()];
            let outcome = agent_run(&adapter,&mut messages,&tokio_util::sync::CancellationToken::new()).await;
            assert!(matches!(&outcome,Err(AgentRunError::Failed(error)) if error.contains("limit")));
            let mut out = Vec::new();assert_eq!(report_agent_oneshot(&mut out,outcome,OutputFormat::Json,false,false),1);
            let status: Value = serde_json::from_slice(&out).unwrap();assert_eq!(status["status"],"error");
        };
        tokio::join!(client,server);
    }).await.unwrap();
}

/// The remote tools of the CLI agent now reach the saved server, so a
/// `remote_delete` must never run unasked. Here `srv-a` is no saved server:
/// the call is refused before any approval is asked, at the default level
/// and at `high` alike, and never reaches the tool engine (a change runs
/// only on a saved server named exactly). The prompt that would ask for a
/// saved one names the server.
#[tokio::test]
async fn cli_runner_denies_a_remote_delete_below_the_all_level() {
    for level in [0, parse_approve_level("high")] {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut cfg = config(format!("http://{}", listener.local_addr().unwrap()));
            cfg.approve_level = level;
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = read_request(&mut socket).await;
                let call = json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{
                    "index":0,"id":"delete-A","type":"function",
                    "function":{"name":"remote_delete","arguments":"{\"server\":\"srv-a\",\"path\":\"/keep/me.txt\"}"}
                }]}}]});
                let done = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
                respond(&mut socket, "200 OK", &format!("data: {call}\n\ndata: {done}\n\ndata: [DONE]\n\n")).await;
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                let messages = request["messages"].as_array().unwrap();
                assert_eq!(messages[3]["tool_call_id"], "delete-A");
                let refused = messages[3]["content"].as_str().unwrap();
                assert!(
                    refused.starts_with("Error: server 'srv-a' is not the name or id of a saved server"),
                    "level {level}: {refused}"
                );
                let done = json!({"choices":[{"delta":{"role":"assistant","content":"Not deleted."},"finish_reason":"stop"}]});
                respond(&mut socket, "200 OK", &format!("data: {done}\n\ndata: [DONE]\n\n")).await;
            };
            let mut messages = vec![serde_json::from_value(json!({"role":"user","content":"delete it"})).unwrap()];
            let (result, ()) = tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server);
            assert_eq!(result.unwrap(), "Not deleted.", "level {level}");
            // Refused before dispatch: the call never reached the tool engine.
            let dispatched = CLI_TOOL_DISPATCHES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|(name, args)| name == "remote_delete" && args["server"] == "srv-a");
            assert!(!dispatched, "level {level}: the denied remote_delete was dispatched");
        })
        .await
        .unwrap();
    }
    let prompt = approval_prompt_lines(
        "remote_delete",
        &json!({"server": "srv-a", "path": "/keep/me.txt"}),
    )
    .unwrap()
    .join("\n");
    assert!(prompt.contains("server: srv-a"), "{prompt}");
    assert!(prompt.contains("path: /keep/me.txt"), "{prompt}");
}

/// Saved profiles that change between the agent's reads, the way another
/// surface deletes and recreates one around an approval: each read takes the
/// next list, and the last one stays.
struct ScriptedProfiles(
    std::sync::Mutex<std::collections::VecDeque<Vec<ftp_client_gui_lib::ai_core::ServerProfile>>>,
);

impl ftp_client_gui_lib::ai_core::CredentialProvider for ScriptedProfiles {
    fn list_servers(&self) -> Result<Vec<ftp_client_gui_lib::ai_core::ServerProfile>, String> {
        let mut lists = self.0.lock().unwrap();
        Ok(if lists.len() > 1 {
            lists.pop_front().unwrap()
        } else {
            lists.front().cloned().unwrap_or_default()
        })
    }
    fn get_credentials(
        &self,
        _: &str,
    ) -> Result<ftp_client_gui_lib::ai_core::ServerCredentials, String> {
        Err("not in this test".into())
    }
    fn get_extra_options(
        &self,
        _: &str,
    ) -> Result<std::collections::HashMap<String, String>, String> {
        Ok(std::collections::HashMap::new())
    }
}

fn profile(id: &str, name: &str) -> ftp_client_gui_lib::ai_core::ServerProfile {
    serde_json::from_value(json!({
        "id": id, "name": name, "host": "h", "port": 22, "username": "u", "protocol": "sftp"
    }))
    .unwrap()
}

/// CodeRabbit on 31e606fee, through the CLI agent's own approval-to-dispatch
/// path, auto-approved at `all`: a `remote_delete` on `staging` approved for
/// one profile, which is then recreated under another id before the call
/// runs, is refused at the recheck and never dispatched; left unchanged, it is
/// dispatched naming the approved id only, which a recreated profile would
/// not have.
#[tokio::test]
async fn a_profile_recreated_around_the_cli_approval_receives_no_write() {
    for recreated in [true, false] {
        let after = if recreated {
            profile("srv_9", "staging")
        } else {
            profile("srv_2", "staging")
        };
        let scripted: std::sync::Arc<dyn ftp_client_gui_lib::ai_core::CredentialProvider> =
            std::sync::Arc::new(ScriptedProfiles(Mutex::new(
                vec![vec![profile("srv_2", "staging")], vec![after]].into(),
            )));
        TEST_AGENT_PROFILES.with(|slot| *slot.borrow_mut() = Some(scripted));
        let path = format!("/recreated-{recreated}.txt");
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut cfg = config(format!("http://{}", listener.local_addr().unwrap()));
            cfg.approve_level = parse_approve_level("all");
            let arguments = json!({"server": "staging", "path": path}).to_string();
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = read_request(&mut socket).await;
                let call = json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{
                    "index":0,"id":"delete-R","type":"function",
                    "function":{"name":"remote_delete","arguments": arguments}
                }]}}]});
                let done = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
                respond(&mut socket, "200 OK", &format!("data: {call}\n\ndata: {done}\n\ndata: [DONE]\n\n")).await;
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                let messages = request["messages"].as_array().unwrap();
                assert_eq!(messages[3]["tool_call_id"], "delete-R");
                let content = messages[3]["content"].as_str().unwrap_or_default().to_string();
                let done = json!({"choices":[{"delta":{"role":"assistant","content":"Done."},"finish_reason":"stop"}]});
                respond(&mut socket, "200 OK", &format!("data: {done}\n\ndata: [DONE]\n\n")).await;
                content
            };
            let mut messages = vec![serde_json::from_value(json!({"role":"user","content":"delete it"})).unwrap()];
            let (result, content) = tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server);
            assert_eq!(result.unwrap(), "Done.");
            let dispatched: Vec<Value> = CLI_TOOL_DISPATCHES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(name, args)| name == "remote_delete" && args["path"] == path.as_str())
                .map(|(_, args)| args.clone())
                .collect();
            if recreated {
                assert!(content.starts_with("Tool call refused: a saved server it names changed"), "{content}");
                assert!(dispatched.is_empty(), "the recreated profile was written to: {dispatched:?}");
            } else {
                assert_eq!(dispatched.len(), 1, "{content}");
                assert_eq!(dispatched[0]["server"], "srv_2", "dispatched by the approved id, never by name");
            }
        })
        .await
        .unwrap();
        TEST_AGENT_PROFILES.with(|slot| *slot.borrow_mut() = None);
    }
}

/// The approval of a change is checked and bound from one profile read
/// (`approve_change_targets`, tested with a scripted provider in
/// `ai_core::tools`), and its refusal comes before the prompt.
#[test]
fn the_cli_refuses_an_unbound_change_target_before_it_asks() {
    let code: String = include_str!("bin/aeroftp_cli.rs")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let bound = code
        .find("let approved_targets = match ftp_client_gui_lib::ai_core::tools::approve_change_targets(")
        .expect("the one-read binding");
    let refused = code[bound..]
        .find("Err(reason) => return Ok(")
        .expect("the refusal")
        + bound;
    let asked = code[bound..]
        .find("prompt_tool_approval(&tc.name")
        .expect("the prompt")
        + bound;
    assert!(
        refused < asked,
        "an unbound target is refused before the prompt asks"
    );
    // The exactness check and the binding are not two reads any more.
    assert!(!code.contains("tools::inexact_change_target("));
}

/// A tool name from the provider with control characters is refused before
/// anything is printed, so an escape sequence cannot rewrite the prompt, and
/// the call never reaches dispatch.
#[tokio::test]
async fn cli_runner_refuses_a_tool_name_with_control_characters() {
    assert!(printable_name("remote_list"));
    assert!(!printable_name("remote_list\u{1b}[2J"));
    assert!(!printable_name("a\nb"));
    assert!(!printable_name(""));
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config(format!("http://{}", listener.local_addr().unwrap()));
        cfg.approve_level = parse_approve_level("all");
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut socket).await;
            let call = json!({"choices":[{"delta":{"role":"assistant","tool_calls":[{
                "index":0,"id":"escape-A","type":"function",
                "function":{"name":"local_list\u{1b}[2J","arguments":"{\"path\":\"/escape-probe\"}"}
            }]}}]});
            let done = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
            respond(&mut socket, "200 OK", &format!("data: {call}\n\ndata: {done}\n\ndata: [DONE]\n\n")).await;
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let messages = request["messages"].as_array().unwrap();
            assert_eq!(messages[3]["tool_call_id"], "escape-A");
            assert!(
                messages[3]["content"].as_str().unwrap().contains("control characters"),
                "{}",
                messages[3]
            );
            let done = json!({"choices":[{"delta":{"role":"assistant","content":"Refused."},"finish_reason":"stop"}]});
            respond(&mut socket, "200 OK", &format!("data: {done}\n\ndata: [DONE]\n\n")).await;
        };
        let mut messages = vec![serde_json::from_value(json!({"role":"user","content":"list"})).unwrap()];
        let (result, ()) = tokio::join!(agent_tool_loop(&cfg, &mut messages, false), server);
        assert_eq!(result.unwrap(), "Refused.");
    })
    .await
    .unwrap();
    let dispatched = CLI_TOOL_DISPATCHES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(_, args)| args["path"] == "/escape-probe");
    assert!(!dispatched, "the refused call was dispatched");
}

/// Concatenated LiveLine pieces (both streams, then stdout pieces alone).
/// This excludes the sink's final newline and does not exercise stream routing.
fn shown_live(chunks: &[(&str, &str, bool)]) -> (String, String) {
    let (mut line, mut terminal, mut stdout) = (LiveLine::default(), String::new(), String::new());
    for (thinking, content, done) in chunks {
        let chunk = ftp_client_gui_lib::ai_stream::StreamChunk {
            content: content.to_string(),
            thinking: Some(thinking.to_string()),
            done: *done,
            ..Default::default()
        };
        for piece in line.pieces(&chunk) {
            match piece {
                LivePiece::Stdout(text) => {
                    terminal.push_str(&text);
                    stdout.push_str(&text);
                }
                LivePiece::Stderr(text) => terminal.push_str(&text),
            }
        }
    }
    let terminal = terminal.replace("\x1b[2m", "").replace("\x1b[0m", "");
    (terminal, stdout)
}

#[test]
fn the_answer_starts_on_a_line_after_the_thinking() {
    let shown = shown_live(&[
        ("I read ", "", false),
        ("both.", "", false),
        ("", "The ", false),
        ("", "words", false),
        ("", "", true),
    ]);
    assert_eq!(shown.0, "I read both.\nThe words");
    assert_eq!(shown.1, "The words", "stdout has the answer alone");
}

#[test]
fn a_line_already_ended_is_not_ended_again() {
    let shown = shown_live(&[("I read both.\n", "", false), ("", "Done\n", false)]);
    assert_eq!(shown.0, "I read both.\nDone\n");
}

#[test]
fn thinking_after_an_answer_starts_on_a_line_of_its_own() {
    let shown = shown_live(&[
        ("", "First", false),
        ("wait", "", false),
        ("", "Second", true),
    ]);
    assert_eq!(shown.0, "First\nwait\nSecond");
    assert_eq!(shown.1, "FirstSecond");
}

#[test]
fn thinking_with_no_answer_ends_its_line_before_the_tools() {
    let shown = shown_live(&[("I need a file", "", false), ("", "", true)]);
    assert_eq!(shown, ("I need a file\n".into(), String::new()));
}
