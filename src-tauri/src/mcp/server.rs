//! MCP server core: async event loop, JSON-RPC routing, capability negotiation
//!
//! Handles initialize handshake, tools/list, tools/call, resources/list,
//! resources/read, prompts/list, prompts/get, and notifications.
//!
//! Uses `tokio::select!` for cancellation support and periodic pool eviction.

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::mcp::notifier::{extract_progress_token, McpNotifier};
use crate::mcp::pool::ConnectionPool;
use crate::mcp::security::RateLimiter;
use crate::mcp::transport::{StdinReader, StdoutWriter};
use crate::mcp::{prompts, resources, tools};

/// Interval for pool idle eviction (60 seconds).
const EVICTION_INTERVAL_SECS: u64 = 60;

/// Maximum time to wait for in-flight tool calls to complete on shutdown.
const SHUTDOWN_DRAIN_SECS: u64 = 10;

/// Hard wall-clock cap for a single MCP tool call. Prevents a wedged provider
/// (TCP half-open, dead SSH session, slow SFTP) from pinning a connection
/// pool slot indefinitely. Override with `AEROFTP_MCP_TOOL_TIMEOUT_SECS`.
const MCP_TOOL_TIMEOUT_DEFAULT_SECS: u64 = 600;

/// The content of a tool result: its JSON as text, then, when the call
/// left warnings the user should see (a replace that could not delete the
/// copy it set aside), one more text block listing them. A warning reported
/// by a call running at the same time lands in whichever result drains the
/// queue first.
fn tool_content(text: String, warnings: Vec<String>) -> serde_json::Value {
    let mut content = vec![json!({ "type": "text", "text": text })];
    if !warnings.is_empty() {
        let listed: Vec<String> = warnings.iter().map(|w| format!("warning: {w}")).collect();
        content.push(json!({ "type": "text", "text": listed.join("\n") }));
    }
    serde_json::Value::Array(content)
}

/// Run a tool call under `timeout` and answer it: with its result, or with
/// the timeout error, and either way with the warnings the call left. The
/// timeout returned before taking them, and they reached the next call's
/// result.
async fn answer_tool_call(
    id: Value,
    tool_name: &str,
    call: impl std::future::Future<Output = (Value, bool)>,
    timeout: Duration,
) -> Value {
    let outcome = tokio::time::timeout(timeout, call).await;
    let warnings = crate::providers::take_warnings();
    let (result, is_error) = match outcome {
        Ok(pair) => pair,
        Err(_) => {
            // Timeout: the call's future was dropped at the await it had
            // reached, which may leave the provider mid-operation (a
            // half-written upload), and the caller's response slot is
            // released so stdin keeps flowing. The pool connection is left
            // in whatever state the provider was in; the pool eviction task
            // will reap it on the next idle sweep.
            let mut error = json!({
                "code": -32000,
                "message": format!(
                    "Tool call '{}' exceeded wall-clock timeout of {:?}",
                    tool_name, timeout
                )
            });
            if !warnings.is_empty() {
                error["data"] = json!({ "warnings": warnings });
            }
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": error
            });
        }
    };

    let text = serde_json::to_string_pretty(&result).unwrap_or_default();
    let content = tool_content(text, warnings);
    if is_error {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": content,
                "isError": true
            }
        })
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": content
            }
        })
    }
}

/// Run a request's `answer` unless `token` is cancelled first. What the
/// call reports is kept per call ([`crate::providers::CallWarnings`]): a
/// tool call puts it in its answer. Returns the answer (none when
/// cancelled) and what no answer took: a cancelled call's warnings, or
/// those of a method whose answer does not carry them. They stayed in the
/// queue, for the next call's result, or were dropped with the scope.
async fn answer_unless_cancelled(
    token: &CancellationToken,
    answer: impl std::future::Future<Output = Option<Value>>,
) -> (Option<Value>, Vec<String>) {
    let warnings = crate::providers::CallWarnings::default();
    let answered = tokio::select! {
        _ = token.cancelled() => None,
        answered = warnings.scope(answer) => answered,
    };
    (answered, warnings.take())
}

fn mcp_tool_timeout() -> Duration {
    let secs = std::env::var("AEROFTP_MCP_TOOL_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(MCP_TOOL_TIMEOUT_DEFAULT_SECS);
    Duration::from_secs(secs)
}

/// Key used for per-profile serialization when a tool call does not name a
/// specific server (non-mutating or cross-server operations).
const GLOBAL_SERIALIZATION_KEY: &str = "__aeroftp_global__";

/// Core MCP server that processes JSON-RPC messages.
pub struct McpServerCore {
    profiles: Arc<Vec<Value>>,
    /// The last profiles the live loader read successfully, shared with
    /// `resources/list` and `resources/read` so both see the same view.
    profile_view: Arc<resources::ProfileView>,
    vault_error: Option<String>,
    pool: Arc<ConnectionPool>,
    rate_limiter: Arc<RateLimiter>,
    in_flight: Arc<Mutex<HashMap<String, CancellationToken>>>,
    /// Per-profile serialization mutexes. Each profile has its own mutex so
    /// that concurrent tool calls against the same server are linearized
    /// (prevents e.g. upload racing a preceding `mkdir` on slow NAS targets),
    /// while different servers continue to run in parallel.
    ///
    /// Storage is `Weak<Mutex<()>>`: once every outstanding tool call releases
    /// its `Arc`, the `Weak` can no longer upgrade and the entry is pruned on
    /// next access. Previously a `HashMap<String, Arc<Mutex<()>>>` leaked one
    /// lock per unique server name for the lifetime of the process.
    profile_locks: Arc<Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>>,
    /// JoinSet of currently dispatched tool-call tasks. Used to drain pending
    /// work on shutdown so responses are not dropped when stdin closes.
    pending_tasks: Arc<Mutex<JoinSet<()>>>,
}

impl McpServerCore {
    pub fn new(
        profiles: Vec<Value>,
        vault_error: Option<String>,
        pool: ConnectionPool,
        rate_limiter: RateLimiter,
    ) -> Self {
        // DAG-P2-01: construct the process-global transfer governor once, when the
        // MCP server context root is built. All MCP transfer tools reach the same
        // singleton via `governor::global()`.
        let _ = crate::transfer_dag::governor::init(
            crate::transfer_dag::governor::GovernorConfig::from_env(),
        );
        Self {
            profiles: Arc::new(profiles),
            profile_view: Arc::new(resources::ProfileView::new()),
            vault_error,
            pool: Arc::new(pool),
            rate_limiter: Arc::new(rate_limiter),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            profile_locks: Arc::new(Mutex::new(HashMap::new())),
            pending_tasks: Arc::new(Mutex::new(JoinSet::new())),
        }
    }

    /// Acquire the per-profile serialization mutex. Tool calls against the
    /// same `profile_key` wait for each other, so e.g. a PUT cannot race a
    /// preceding MKDIR on the same server.
    ///
    /// Uses `Weak` storage: the returned strong `Arc` keeps the lock alive
    /// only as long as callers hold it; when the last caller drops it, the
    /// `Weak` stored in the map no longer upgrades and the entry is pruned.
    async fn profile_mutex(&self, profile_key: &str) -> Arc<Mutex<()>> {
        let mut locks = self.profile_locks.lock().await;

        // Try to upgrade the existing weak reference.
        if let Some(weak) = locks.get(profile_key) {
            if let Some(strong) = weak.upgrade() {
                return strong;
            }
        }

        // Opportunistic GC: prune dead Weak entries so the map does not grow
        // monotonically across many unique server names.
        locks.retain(|_, weak| weak.strong_count() > 0);

        let strong = Arc::new(Mutex::new(()));
        locks.insert(profile_key.to_string(), Arc::downgrade(&strong));
        strong
    }

    /// Run the server main loop. Returns exit code (0 = clean shutdown).
    pub async fn run(&mut self) -> i32 {
        let mut reader = StdinReader::new();
        let writer = Arc::new(StdoutWriter::new());
        let mut eviction_interval =
            tokio::time::interval(std::time::Duration::from_secs(EVICTION_INTERVAL_SECS));

        loop {
            tokio::select! {
                biased;

                maybe_line = reader.next_line() => {
                    match maybe_line {
                        None => {
                            eprintln!("[mcp] stdin closed, draining in-flight tasks");
                            self.drain_pending(Duration::from_secs(SHUTDOWN_DRAIN_SECS)).await;
                            return 0;
                        }
                        Some(Err(e)) => {
                            let error_resp = json!({
                                "jsonrpc": "2.0",
                                "id": null,
                                "error": { "code": -32600, "message": e.to_string() }
                            });
                            let _ = writer.write_message(&error_resp).await;
                            continue;
                        }
                        Some(Ok(line)) => {
                            if line.is_empty() {
                                continue;
                            }
                            self.handle_message(&line, Arc::clone(&writer)).await;
                        }
                    }
                }

                _ = eviction_interval.tick() => {
                    self.pool.evict_idle().await;
                }
            }
        }
    }

    /// Wait for all spawned tool-call tasks to finish, up to `timeout`.
    /// Called on shutdown so in-flight responses are not dropped when stdin
    /// closes. Tasks that exceed the timeout are abandoned.
    async fn drain_pending(&self, timeout: Duration) {
        let tasks = Arc::clone(&self.pending_tasks);
        let drain = async move {
            let mut set = tasks.lock().await;
            while set.join_next().await.is_some() {}
        };
        let _ = tokio::time::timeout(timeout, drain).await;
    }

    /// Parse and route a single JSON-RPC message.
    async fn handle_message(&self, line: &str, writer: Arc<StdoutWriter>) {
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {}", e) }
                });
                let _ = writer.write_message(&resp).await;
                return;
            }
        };

        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");

        match method {
            "notifications/initialized" => return,
            "notifications/cancelled" => {
                let reason = req
                    .get("params")
                    .and_then(|params| params.get("reason"))
                    .and_then(|value| value.as_str());

                let Some(request_id) = cancelled_request_key(&req) else {
                    return;
                };

                if let Some(token) = self.in_flight.lock().await.remove(&request_id) {
                    if let Some(reason) = reason {
                        eprintln!(
                            "[mcp] cancellation requested for {}: {}",
                            request_id, reason
                        );
                    } else {
                        eprintln!("[mcp] cancellation requested for {}", request_id);
                    }
                    token.cancel();
                }
                return;
            }
            _ => {}
        }

        if method == "initialize" {
            if let Some(resp) = process_request(
                req,
                Arc::clone(&self.profiles),
                Arc::clone(&self.profile_view),
                self.vault_error.clone(),
                Arc::clone(&self.pool),
                Arc::clone(&self.rate_limiter),
                None,
            )
            .await
            {
                let _ = writer.write_message(&resp).await;
            }
            return;
        }

        let Some(request_id) = request_id_key(&id) else {
            return;
        };

        let token = CancellationToken::new();
        self.in_flight
            .lock()
            .await
            .insert(request_id.clone(), token.clone());

        // Pick a serialization key so that tool calls against the same server
        // run one at a time. Non-server operations use a shared global bucket
        // that does not block cross-server parallelism.
        let serialization_key = if method == "tools/call" {
            extract_tool_call_server(&req).unwrap_or_else(|| GLOBAL_SERIALIZATION_KEY.to_string())
        } else {
            GLOBAL_SERIALIZATION_KEY.to_string()
        };
        let profile_mutex = self.profile_mutex(&serialization_key).await;

        let profiles = Arc::clone(&self.profiles);
        let profile_view = Arc::clone(&self.profile_view);
        let vault_error = self.vault_error.clone();
        let pool = Arc::clone(&self.pool);
        let rate_limiter = Arc::clone(&self.rate_limiter);
        let in_flight = Arc::clone(&self.in_flight);

        // Capture the MCP progress token (if any) so long-running tool calls
        // can stream `notifications/progress` back on the shared writer.
        let notifier = if method == "tools/call" {
            Some(McpNotifier::new(
                Arc::clone(&writer),
                extract_progress_token(&req),
            ))
        } else {
            None
        };

        let mut tasks = self.pending_tasks.lock().await;
        // Drain finished handles so the JoinSet does not accumulate completed
        // tasks across long server lifetimes. try_join_next is non-blocking.
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            // Serialize tool calls per-server. The global lock is effectively
            // a single-slot path shared by operations that do not name a
            // specific server (tools/list, resources/*, etc.).
            let _permit = profile_mutex.lock().await;

            // Boxed: this task runs on a tokio worker (2 MiB of stack), and
            // a debug build copies an unboxed request future into the frame
            // of every layer that wraps it (this task, the cancellation
            // select, the warnings scope). That alone took most of the
            // stack, and the first `tools/list` aborted the server.
            let response_future = Box::pin(process_request(
                req,
                profiles,
                profile_view,
                vault_error,
                pool,
                rate_limiter,
                notifier,
            ));

            let (answer, untaken) = answer_unless_cancelled(&token, response_future).await;
            if let Some(resp) = answer {
                let _ = writer.write_message(&resp).await;
            }
            // What the request left for the user and no answer carried (a
            // cancelled request gets none) goes to stderr, the server's log.
            for warning in untaken {
                eprintln!("[mcp] warning from request {request_id}: {warning}");
            }

            in_flight.lock().await.remove(&request_id);
        });
    }
}

/// Extract the `server` argument from a tools/call request so that calls
/// against the same profile can be serialized. Returns `None` for tool calls
/// without a server argument (e.g. `aeroftp_list_servers`).
fn extract_tool_call_server(req: &Value) -> Option<String> {
    let params = req.get("params")?;
    let args = params.get("arguments")?;
    let server = args.get("server").and_then(|v| v.as_str())?;
    if server.is_empty() {
        None
    } else {
        Some(format!("server:{}", server.to_lowercase()))
    }
}

/// Validate that the arguments satisfy the tool's `required` field list.
/// Returns `Ok(())` if all required fields are present and non-null, otherwise
/// returns a descriptive error message suitable for the `-32602 Invalid params`
/// JSON-RPC error.
fn validate_required_fields(tool_name: &str, args: &Value, schema: &Value) -> Result<(), String> {
    let required = schema.get("required").and_then(|v| v.as_array());
    let Some(required) = required else {
        return Ok(());
    };
    let mut missing = Vec::new();
    for field in required {
        let Some(key) = field.as_str() else { continue };
        let present = args
            .get(key)
            .map(|v| !(v.is_null() || v.as_str() == Some("")))
            .unwrap_or(false);
        if !present {
            missing.push(key);
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Invalid params for '{}': missing required field{} {}",
            tool_name,
            if missing.len() == 1 { "" } else { "s" },
            missing
                .iter()
                .map(|k| format!("'{}'", k))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

fn request_id_key(id: &Value) -> Option<String> {
    if id.is_null() {
        None
    } else {
        serde_json::to_string(id).ok()
    }
}

fn cancelled_request_key(req: &Value) -> Option<String> {
    req.get("params")
        .and_then(|params| params.get("requestId"))
        .and_then(request_id_key)
}

async fn process_request(
    req: Value,
    profiles: Arc<Vec<Value>>,
    profile_view: Arc<resources::ProfileView>,
    vault_error: Option<String>,
    pool: Arc<ConnectionPool>,
    rate_limiter: Arc<RateLimiter>,
    notifier: Option<McpNotifier>,
) -> Option<Value> {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                    "prompts": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "aeroftp-mcp",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }
        })),

        "tools/list" => {
            let tool_list: Vec<Value> = tools::tool_definitions()
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.input_schema,
                    })
                })
                .collect();
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_list }
            }))
        }

        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(json!({}));
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));

            let tool_def = tools::tool_definitions()
                .into_iter()
                .find(|t| t.name == tool_name);

            let Some(tool_def) = tool_def else {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32601,
                        "message": format!("Unknown tool: {}", tool_name)
                    }
                }));
            };

            // Validate required arguments against the tool's declared schema
            // BEFORE dispatching. Without this, missing fields reach the
            // provider and surface as misleading errors like "bucket required"
            // (the provider checks its own config, not the caller's intent).
            if let Err(msg) = validate_required_fields(tool_name, &args, &tool_def.input_schema) {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32602,
                        "message": msg,
                    }
                }));
            }

            // Boxed for the same reason as the request around it: the
            // executor's state covers every tool, and inline it would make
            // each request future that size.
            let exec_future = Box::pin(tools::execute_tool(
                tool_name,
                &args,
                &pool,
                &rate_limiter,
                notifier.as_ref(),
            ));
            Some(answer_tool_call(id, tool_name, exec_future, mcp_tool_timeout()).await)
        }

        "resources/list" => {
            // The same live view `resources/read` resolves URIs against
            // (comment 4893376634): a profile added or removed after startup
            // is listed or dropped here without a restart. On a failed live
            // read the last good view is listed, never the startup snapshot
            // presented as current.
            let (live_profiles, stale) = profile_view.current(&profiles, || profile_view.load());
            let listed = resources::resource_list(&live_profiles, &vault_error);
            let mut result = json!({ "resources": listed });
            if stale {
                result["_meta"] = json!({ "aeroftp/stale": true });
            }
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }))
        }

        "resources/templates/list" => {
            let templates = resources::resource_templates();
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "resourceTemplates": templates }
            }))
        }

        "resources/read" => {
            let params = req.get("params").cloned().unwrap_or(json!({}));
            let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");

            match resources::read_resource(uri, &profile_view, &profiles, &vault_error, &pool).await
            {
                Some((mime, text)) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "contents": [{
                            "uri": uri,
                            "mimeType": mime,
                            "text": text
                        }]
                    }
                })),
                None => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32002,
                        "message": format!("Resource not found: {}", uri)
                    }
                })),
            }
        }

        "prompts/list" => {
            let prompt_list = prompts::prompts_list();
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "prompts": prompt_list }
            }))
        }

        "prompts/get" => {
            let params = req.get("params").cloned().unwrap_or(json!({}));
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));

            match prompts::get_prompt(name, &arguments) {
                Some(messages) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "messages": messages }
                })),
                None => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32601,
                        "message": format!("Prompt not found: {}", name)
                    }
                })),
            }
        }

        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),

        _ => {
            if id.is_null() {
                None
            } else {
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32601,
                        "message": format!("Method not found: {}", method)
                    }
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::{
        answer_tool_call, answer_unless_cancelled, cancelled_request_key, process_request,
        request_id_key,
    };
    use crate::mcp::pool::ConnectionPool;
    use crate::mcp::security::RateLimiter;
    use serde_json::json;

    async fn dispatch(
        req: serde_json::Value,
        profiles: Vec<serde_json::Value>,
    ) -> serde_json::Value {
        // The transcript reads the profiles it is given, never the vault a
        // parallel test left open (review on #1712).
        let live = profiles.clone();
        process_request(
            req,
            Arc::new(profiles),
            Arc::new(crate::mcp::resources::ProfileView::with_loader(move || {
                Ok(live.clone())
            })),
            None,
            Arc::new(ConnectionPool::new(10, Duration::from_secs(300))),
            Arc::new(RateLimiter::new()),
            None,
        )
        .await
        .expect("request should return a response")
    }

    #[test]
    fn request_id_key_serializes_non_null_ids() {
        assert_eq!(request_id_key(&json!(42)).as_deref(), Some("42"));
        assert_eq!(
            request_id_key(&json!("req-1")).as_deref(),
            Some("\"req-1\"")
        );
    }

    #[test]
    fn request_id_key_rejects_null() {
        assert_eq!(request_id_key(&json!(null)), None);
    }

    #[test]
    fn cancelled_request_key_extracts_nested_request_id() {
        let req = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": "abc-123" }
        });

        assert_eq!(cancelled_request_key(&req).as_deref(), Some("\"abc-123\""));
    }

    #[test]
    fn cancelled_request_key_requires_request_id() {
        let req = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "reason": "user cancelled" }
        });

        assert_eq!(cancelled_request_key(&req), None);
    }

    #[tokio::test]
    async fn initialize_response_advertises_expected_capabilities() {
        let response = dispatch(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "clientInfo": { "name": "test-client", "version": "0.1.0" }
                }
            }),
            vec![],
        )
        .await;

        assert_eq!(response["jsonrpc"], json!("2.0"));
        assert_eq!(response["id"], json!(1));
        assert_eq!(response["result"]["protocolVersion"], json!("2024-11-05"));
        assert_eq!(
            response["result"]["capabilities"]["tools"]["listChanged"],
            json!(false)
        );
        assert_eq!(
            response["result"]["capabilities"]["resources"]["subscribe"],
            json!(false)
        );
        assert_eq!(
            response["result"]["capabilities"]["prompts"]["listChanged"],
            json!(false)
        );
        assert_eq!(
            response["result"]["serverInfo"]["name"],
            json!("aeroftp-mcp")
        );
    }

    #[tokio::test]
    async fn transcript_lists_tools_resources_and_prompts() {
        let profiles = vec![json!({
            "id": "srv_123",
            "name": "Production",
            "protocol": "sftp",
            "host": "prod.example.com",
            "port": 22,
            "username": "deploy",
            "initialPath": "/var/www"
        })];

        let tools = dispatch(
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            profiles.clone(),
        )
        .await;
        let tool_list = tools["result"]["tools"].as_array().expect("tools array");
        assert!(tool_list.len() >= 17);
        assert!(tool_list
            .iter()
            .any(|tool| tool["name"] == json!("aeroftp_list_servers")));
        assert!(tool_list
            .iter()
            .any(|tool| tool["name"] == json!("aeroftp_delete")));
        assert!(tool_list
            .iter()
            .any(|tool| tool["name"] == json!("aeroftp_close_connection")));

        let resources = dispatch(
            json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }),
            profiles.clone(),
        )
        .await;
        let resource_list = resources["result"]["resources"]
            .as_array()
            .expect("resources array");
        assert_eq!(resource_list.len(), 5);
        assert!(resource_list
            .iter()
            .any(|resource| resource["uri"] == json!("aeroftp://profiles")));
        assert!(resource_list
            .iter()
            .any(|resource| resource["uri"] == json!("aeroftp://profiles/srv_123")));

        let profile_resource = dispatch(
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "resources/read",
                "params": { "uri": "aeroftp://profiles/srv_123" }
            }),
            profiles.clone(),
        )
        .await;
        let profile_text = profile_resource["result"]["contents"][0]["text"]
            .as_str()
            .expect("profile resource text");
        assert!(profile_text.contains("Production"));
        assert!(profile_text.contains("prod.example.com"));

        let prompts = dispatch(
            json!({ "jsonrpc": "2.0", "id": 5, "method": "prompts/list" }),
            profiles.clone(),
        )
        .await;
        let prompt_list = prompts["result"]["prompts"]
            .as_array()
            .expect("prompts array");
        assert_eq!(prompt_list.len(), 4);
        assert!(prompt_list
            .iter()
            .any(|prompt| prompt["name"] == json!("deploy_files")));

        let deploy_prompt = dispatch(
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "prompts/get",
                "params": {
                    "name": "deploy_files",
                    "arguments": {
                        "server": "Production",
                        "local_dir": "./dist",
                        "remote_dir": "/var/www"
                    }
                }
            }),
            profiles,
        )
        .await;
        let deploy_text = deploy_prompt["result"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("deploy prompt text");
        assert!(deploy_text.contains("aeroftp_list_servers"));
        assert!(deploy_text.contains("aeroftp_upload_file"));
        assert!(deploy_text.contains("/var/www"));
    }

    /// Review on #1712 (M17): the transcript reads the profiles it is
    /// given. With an unrelated synthetic vault open (whose own live read
    /// lists another profile) and with the vault closed, it lists the same
    /// five resources and resolves `srv_123`.
    #[tokio::test]
    async fn the_transcript_does_not_depend_on_an_open_vault() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::server::tests::the_transcript_does_not_depend_on_an_open_vault",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        let _guard = crate::user_partitions::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic transcript fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic transcript fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        crate::user_partitions::cli_replace_server_profiles_for_user(
            &store,
            user,
            &[json!({
                "id": "srv_other", "name": "Other", "protocol": "sftp",
                "host": "other.example.com", "port": 22, "username": "u",
            })],
        )
        .unwrap();
        // The vault is open and lists another profile: what the server's own
        // live view would read.
        let live = crate::mcp::resources::ProfileView::new().load().unwrap();
        assert_eq!(live.len(), 1, "{live:?}");
        assert_eq!(live[0]["id"], json!("srv_other"));
        let profiles = vec![json!({
            "id": "srv_123", "name": "Production", "protocol": "sftp",
            "host": "prod.example.com", "port": 22, "username": "deploy",
            "initialPath": "/var/www"
        })];
        for vault_open in [true, false] {
            if !vault_open {
                CredentialStore::clear_cache();
            }
            let listed = dispatch(
                json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" }),
                profiles.clone(),
            )
            .await;
            let listed = listed["result"]["resources"].as_array().unwrap().clone();
            assert_eq!(listed.len(), 5, "vault open: {vault_open}");
            assert!(listed
                .iter()
                .any(|r| r["uri"] == json!("aeroftp://profiles/srv_123")));
            let read = dispatch(
                json!({
                    "jsonrpc": "2.0", "id": 4, "method": "resources/read",
                    "params": { "uri": "aeroftp://profiles/srv_123" }
                }),
                profiles.clone(),
            )
            .await;
            assert!(
                read["result"]["contents"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Production")),
                "vault open: {vault_open}: {read}"
            );
        }
    }

    /// `resources/list` enumerates the live profile view, the same one
    /// `resources/read` resolves URIs against: a profile added after startup
    /// is listed, and one removed after startup is no longer advertised, all
    /// without restarting the server (review on #1712, comment 4893376634).
    #[tokio::test]
    async fn resources_list_reflects_profiles_added_and_removed_after_startup() {
        if !crate::provider_commands::isolated_account_fixture::in_isolated_child(
            "mcp::server::tests::resources_list_reflects_profiles_added_and_removed_after_startup",
        ) {
            return;
        }
        use crate::credential_store::CredentialStore;
        let _guard = crate::user_partitions::test_lock();
        CredentialStore::clear_cache();
        CredentialStore::bootstrap_master_password("synthetic mcp list fixture").unwrap();
        CredentialStore::unlock_with_master("synthetic mcp list fixture", None).unwrap();
        let store = CredentialStore::from_cache().unwrap();
        let one = json!({
            "id": "srv_one", "name": "One", "protocol": "sftp",
            "host": "one.example.com", "port": 22, "username": "u",
        });
        let two = json!({
            "id": "srv_two", "name": "Two", "protocol": "sftp",
            "host": "two.example.com", "port": 22, "username": "u",
        });
        crate::user_partitions::init_or_migrate_cli(&store).unwrap();
        let user = crate::user_partitions::cli_get_active_user(&store)
            .unwrap()
            .expect("the fixture account")
            .id;
        let save = |profiles: &Vec<serde_json::Value>| {
            crate::user_partitions::cli_replace_server_profiles_for_user(&store, user, profiles)
                .unwrap();
        };
        save(&vec![one.clone()]);
        // The startup snapshot the server was built with holds only `one`.
        let startup = super::super::load_safe_profiles().unwrap();
        assert_eq!(startup.len(), 1, "{startup:?}");
        let profiles = Arc::new(startup);
        let view = Arc::new(crate::mcp::resources::ProfileView::new());
        let pool = Arc::new(ConnectionPool::new(10, Duration::from_secs(300)));
        let limiter = Arc::new(RateLimiter::new());
        let request = |method: &str, params: serde_json::Value| json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let listed_uris = |response: &serde_json::Value| -> Vec<String> {
            response["result"]["resources"]
                .as_array()
                .expect("resources array")
                .iter()
                .filter_map(|r| r["uri"].as_str().map(str::to_string))
                .collect()
        };
        let list = || async {
            process_request(
                request("resources/list", json!({})),
                Arc::clone(&profiles),
                Arc::clone(&view),
                None,
                Arc::clone(&pool),
                Arc::clone(&limiter),
                None,
            )
            .await
            .expect("request should return a response")
        };

        let uris = listed_uris(&list().await);
        assert!(
            uris.iter().any(|u| u == "aeroftp://profiles/srv_one"),
            "{uris:?}"
        );
        assert!(
            !uris.iter().any(|u| u == "aeroftp://profiles/srv_two"),
            "{uris:?}"
        );

        // Added after startup: listed on the next `resources/list`.
        save(&vec![one.clone(), two.clone()]);
        let uris = listed_uris(&list().await);
        assert!(
            uris.iter().any(|u| u == "aeroftp://profiles/srv_one"),
            "{uris:?}"
        );
        assert!(
            uris.iter().any(|u| u == "aeroftp://profiles/srv_two"),
            "{uris:?}"
        );

        // Removed after startup: no longer advertised, and its URI does not
        // resolve any more.
        save(&vec![two.clone()]);
        let uris = listed_uris(&list().await);
        assert!(
            !uris.iter().any(|u| u == "aeroftp://profiles/srv_one"),
            "{uris:?}"
        );
        assert!(
            uris.iter().any(|u| u == "aeroftp://profiles/srv_two"),
            "{uris:?}"
        );
        let read = process_request(
            request(
                "resources/read",
                json!({"uri": "aeroftp://profiles/srv_one"}),
            ),
            Arc::clone(&profiles),
            Arc::clone(&view),
            None,
            Arc::clone(&pool),
            Arc::clone(&limiter),
            None,
        )
        .await
        .expect("request should return a response");
        assert_eq!(read["error"]["code"], json!(-32002), "{read}");
        assert!(list().await["result"].get("_meta").is_none());
        CredentialStore::clear_cache();
        let stale = list().await;
        assert_eq!(stale["result"]["_meta"]["aeroftp/stale"], true, "{stale}");
        assert_eq!(listed_uris(&stale), uris);
    }

    /// A warning a call left for the user (a replace that could not delete
    /// the copy it set aside) reached only the process's stderr at exit, and
    /// an MCP client never saw it: it now comes back with the tool result.
    #[tokio::test]
    async fn a_warning_left_by_a_tool_call_comes_back_in_its_result() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        crate::providers::report_warning("left /d/.a.txt.aeroftp-replaced-1".to_string());
        let reply = dispatch(
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": { "name": "aeroftp_list_servers", "arguments": {} }
            }),
            vec![],
        )
        .await;
        let content = reply["result"]["content"].as_array().expect("content");
        assert_eq!(content.len(), 2, "{reply}");
        assert_eq!(
            content[1]["text"],
            json!("warning: left /d/.a.txt.aeroftp-replaced-1")
        );
        assert!(crate::providers::take_warnings().is_empty(), "drained");
    }

    /// A tool call that timed out returned before taking what it left for
    /// the user, and the warning came back with the next call's result. It
    /// comes back with the timeout error.
    #[tokio::test]
    async fn a_timed_out_tool_call_answers_with_the_warnings_it_left() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        let slow = async {
            crate::providers::report_warning("left /d/.a.txt.aeroftp-replaced-2".to_string());
            std::future::pending::<(serde_json::Value, bool)>().await
        };
        // Inside the per-call scope, as the server runs every request.
        let scope = crate::providers::CallWarnings::default();
        let answer = scope
            .scope(answer_tool_call(
                json!(12),
                "slow",
                slow,
                Duration::from_millis(20),
            ))
            .await;
        assert_eq!(answer["error"]["code"], json!(-32000), "{answer}");
        assert_eq!(
            answer["error"]["data"]["warnings"],
            json!(["left /d/.a.txt.aeroftp-replaced-2"]),
            "{answer}"
        );
        assert!(scope.take().is_empty(), "taken with the answer");
        assert!(crate::providers::take_warnings().is_empty(), "drained");
    }

    /// A cancelled request gets no answer, and what it left for the user
    /// stayed in the queue for the next call's result. The cancelled call
    /// hands it back, for the server's log.
    #[tokio::test]
    async fn a_cancelled_call_hands_back_the_warnings_it_left() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        let token = tokio_util::sync::CancellationToken::new();
        let cancel = token.clone();
        let answer = async move {
            crate::providers::report_warning("left /d/.a.txt.aeroftp-replaced-3".to_string());
            cancel.cancel();
            std::future::pending::<Option<serde_json::Value>>().await
        };
        let (answer, untaken) = answer_unless_cancelled(&token, answer).await;
        assert_eq!(answer, None);
        assert_eq!(untaken, ["left /d/.a.txt.aeroftp-replaced-3"]);
        assert!(
            crate::providers::take_warnings().is_empty(),
            "nothing stays for the next call"
        );
    }

    /// A request answered without taking its warnings (a method whose answer
    /// does not carry them) dropped them with its scope, silently. They are
    /// handed back with the answer, for the server's log.
    #[tokio::test]
    async fn an_answer_that_does_not_take_its_warnings_hands_them_back() {
        // The process-wide warning queue is one for every test of the run.
        let _warning_queue = crate::providers::WARNING_QUEUE_TEST_LOCK.lock().await;
        let token = tokio_util::sync::CancellationToken::new();
        let answer = async {
            crate::providers::report_warning("left /d/.a.txt.aeroftp-replaced-4".to_string());
            Some(json!({ "jsonrpc": "2.0", "id": 13, "result": {} }))
        };
        let (answer, untaken) = answer_unless_cancelled(&token, answer).await;
        assert_eq!(answer.map(|a| a["id"].clone()), Some(json!(13)));
        assert_eq!(untaken, ["left /d/.a.txt.aeroftp-replaced-4"]);
    }

    #[tokio::test]
    async fn transcript_returns_expected_errors_for_unknown_entities() {
        let unknown_tool = dispatch(
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "aeroftp_not_real",
                    "arguments": {}
                }
            }),
            vec![],
        )
        .await;
        assert_eq!(unknown_tool["error"]["code"], json!(-32601));
        assert!(unknown_tool["error"]["message"]
            .as_str()
            .expect("tool error message")
            .contains("Unknown tool"));

        let unknown_resource = dispatch(
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "resources/read",
                "params": { "uri": "aeroftp://profiles/does-not-exist" }
            }),
            vec![],
        )
        .await;
        assert_eq!(unknown_resource["error"]["code"], json!(-32002));

        let unknown_prompt = dispatch(
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "prompts/get",
                "params": { "name": "not-a-prompt", "arguments": {} }
            }),
            vec![],
        )
        .await;
        assert_eq!(unknown_prompt["error"]["code"], json!(-32601));
        assert!(unknown_prompt["error"]["message"]
            .as_str()
            .expect("prompt error message")
            .contains("Prompt not found"));
    }
}
