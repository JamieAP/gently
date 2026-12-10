//! `gently mcp` - a stdio MCP server exposing the collector's read surface as
//! tools the harness can call to introspect its own traces.
//!
//! Implements the Model Context Protocol JSON-RPC 2.0 stdio transport directly
//! (newline-delimited messages). Hand-rolling the small, well-specified handshake
//! keeps the dependency surface minimal and avoids SDK version churn. All tools
//! are read-only.

use crate::config::Config;
use crate::mcp_jq;
use crate::query_client::{
    QueryClient, RawMode, SpanFilters, StatsFilters, TraceFilters, TurnFilters,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, Write};

const MAX_FRAME_BYTES: usize = 1024 * 1024;

const PROTOCOL_VERSION: &str = "2025-06-18";

/// Returned in `initialize.result.instructions` so every MCP client (Antigravity,
/// Claude Code, Codex) learns recommended workflows without a standalone skill.
const SERVER_INSTRUCTIONS: &str = "\
# Gently MCP: recommended workflows

Gently exposes read-only OpenTelemetry traces captured across coding harnesses (claude-code, codex, antigravity).

## Core rules (context, speed, privacy)
- Metadata first: default to raw=0. Only pass raw=1 or call search_content / files_touched after narrowing to specific sessions, turns, or spans. If raw resolution is disabled, fall back to metadata tools instead of retrying raw calls.
- Keep payloads small: pass view=\"compact\" on search_spans, get_turn, get_trace_page, and get_trace, and project only the fields you need with jq.
- Use convenient selectors: most single-trace tools accept session_id (or an unambiguous hex prefix) in place of trace_id, relative windows like last=\"24h\" or \"7d\", and negative turn ordinals (ordinal=-1 is the latest turn).
- Self-observation: when the harness hooks MCP calls, your own Gently queries can appear as call_mcp_tool or mcp__gently__* spans in the live trace.

## Delegate broad exploration and synthesis to a lightweight subagent
Gently MCP is deterministic and read-only: it does no server-side LLM sampling. For open-ended questions across multiple sessions, large traces (1,000+ spans), or synthesizing decrypted content:
- Delegate to a fast, lightweight subagent (if your harness supports subagents or workflows) that has the Gently tools, scoped by last, cwd, or session_id.
- Have it return only a concise, evidence-backed summary citing trace_id, turn_id or ordinal, and span_id, so raw spans stay out of the parent context.
- To audit several sessions or turns, fan out read-only queries in parallel instead of dumping spans serially into the main thread.

## Workflow patterns

### 1. Understand or resume a session (\"What happened in X?\")
1. list_traces(last=\"24h\", cwd=\"<repo>\", limit=10); filter by harness, model, has_errors=true, or min_turns; check span_count.
2. Under ~1,000 spans: session_overview(session_id=...) (add jq to keep only needed sections; raw=1 only if prompt/reply previews are needed).
3. 1,000+ spans: list_turns + trace_stats + list_errors(limit=20), then get_turn(ordinal=-1, view=\"compact\") or get_waterfall(ordinal=-1).

### 2. Debug failures (\"Why did it break?\")
1. list_errors(last=\"24h\", limit=20), optionally filtered by session_id, tool_category=\"shell\", or tool_name.
2. get_span_context(session_id=..., span_id=..., window=3) for ancestors and neighboring calls.
3. Add raw=1 only on the targeted call when error output or tool arguments are required.

### 3. Fuzzy lookup across past sessions (\"Where did I fix or mention X?\")
1. Narrow with metadata: list_traces(cwd=..., last=\"7d\"), search_spans(query=..., last=\"7d\") for public metadata (model, tool, error_type, mcp_server, agent_type), or search_spans(tool_category=\"file_write,shell\", last=\"7d\", view=\"compact\").
2. Exact keywords/symbols: search_content(query=..., cwd=..., last=\"7d\") runs bounded live local decryption in RAM (1 Touch ID batch prompt per call); pass queries=[...] (1-20 queries) to run a batch against one decryption prompt; use regex=true for exact error codes or patterns.
3. Conceptual / paraphrase lookup: search_content(query=..., mode=\"semantic\", cwd=..., last=\"7d\") (or queries=[...]) ranks full cleaned turns and errors with local MTPLX 0.6B embeddings + top-20 full-doc rerank confidence (low_confidence=true when max rerank_prob < 0.5) and reuses GSV2 age-sealed vector shards (shards_only=true scans indexed shards in 1 Touch ID without re-fetching collector spans).
4. Zoom into hits with get_span_context or get_turn(view=\"compact\"); delegate multi-session synthesis to a lightweight subagent.

### 4. Change archaeology (\"What files were touched?\")
- With raw resolution enabled: files_touched(session_id=..., ordinal=...); omit ordinal for the whole trace.
- Metadata-only fallback: search_spans(session_id=..., tool_category=\"file_write,file_read\", view=\"compact\").

### 5. Latency, subagent, and token or cost profiling (\"Where did time or tokens go?\")
- Tokens and cost: token_usage(group_by=\"model,harness\", last=\"7d\"), or group_by=\"session\" or \"turn\" with trace_id. estimated_usd is null (never partial) if any model is unpriced; check unpriced_calls and unpriced_tokens.
- Slow tools and timelines: trace_stats(session_id=...) plus get_waterfall(session_id=..., ordinal=...).
- Subagents: list_subagents(session_id=...) for durations and span, tool, and error counts.
- Turn regression: compare_turns(session_id=..., turn_a=\"1\", turn_b=\"-1\") for side-by-side duration, tool, error, and token deltas.
";

pub fn run() -> Result<()> {
    let cfg = Config::load()?;
    let client = QueryClient::new(&cfg)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let tools = Tools {
        config: &cfg,
        client: &client,
        runtime: &runtime,
        state_dir: &cfg.state_dir,
        capture_usage: cfg.capture_usage,
    };
    serve(stdin_lock(), &mut std::io::stdout(), &tools)
}

fn stdin_lock() -> std::io::StdinLock<'static> {
    std::io::stdin().lock()
}

#[derive(Debug)]
struct RpcError(i32, String);
fn rpc_failure(code: i32, message: impl Into<String>) -> RpcError {
    RpcError(code, message.into())
}

#[derive(Debug, thiserror::Error)]
enum ToolFailure {
    #[error("Local jq filter failed; correct the filter syntax or operation.")]
    Filter,
    #[error("Local jq filter could not be parsed; check jq syntax.")]
    FilterParse,
    #[error("Local jq filter could not be compiled; check filter names and arity.")]
    FilterCompile,
    #[error("Local jq filter failed at runtime; check field types and null handling.")]
    FilterRuntime,
    #[error("Tool payload exceeds the local jq worker input size limit; use a narrower query or get_trace_page.")]
    FilterInputTooLarge,
    #[error(
        "tool result is {0} bytes, over the {limit}-byte limit; \
         select fields with jq (for example map({{span_id, name, tool_name, status}})) \
         or use search_spans with trace_id and limit, or read one turn with get_turn",
        limit = MAX_TOOL_RESULT_BYTES
    )]
    ResultTooLarge(usize),
}
const COLLECTOR_FAILURE: &str =
    "Collector query failed; check collector availability, authorization and query arguments.";
fn tool_failure(error: &anyhow::Error) -> String {
    if let Some(error) = error.downcast_ref::<ToolFailure>() {
        return error.to_string();
    }
    if let Some(error) = error.downcast_ref::<crate::explore::ExploreError>() {
        return error.to_string();
    }
    if let Some(error) = error.downcast_ref::<crate::query_client::QueryFailure>() {
        return error.to_string();
    }
    if let Some(error) = error.downcast_ref::<crate::usage_report::UsageFailure>() {
        return error.to_string();
    }
    if let Some(error) = error.downcast_ref::<crate::semantic_client::SemanticFailure>() {
        return error.to_string();
    }
    COLLECTOR_FAILURE.into()
}

fn valid_id(id: &Value) -> bool {
    id.is_string() || id.as_i64().is_some() || id.as_u64().is_some()
}

fn rpc_error(id: Value, error: RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": error.0, "message": error.1}})
}

// Read bounded frames and drain an oversized frame without allocating its tail.
fn frame(input: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let mut oversized = false;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok((!bytes.is_empty() || oversized).then_some(bytes));
        }
        let length = chunk
            .iter()
            .position(|&v| v == b'\n')
            .map_or(chunk.len(), |i| i + 1);
        let finished = chunk[length - 1] == b'\n';
        if !oversized && bytes.len() + length <= MAX_FRAME_BYTES {
            bytes.extend_from_slice(&chunk[..length]);
        } else {
            oversized = true;
            bytes.clear();
        }
        input.consume(length);
        if finished {
            // An empty sentinel is an invalid/oversized frame, never a notification.
            return Ok(Some(bytes));
        }
    }
}

/// What tool calls read from: the collector, and the state directory that
/// may hold the owner's usage price table.
struct Tools<'a> {
    config: &'a Config,
    client: &'a QueryClient,
    runtime: &'a tokio::runtime::Runtime,
    state_dir: &'a std::path::Path,
    /// Whether this device reads Claude transcripts for usage.
    capture_usage: bool,
}

struct ZeroizingRowsGuard(Vec<crate::query_client::SpanRow>);

impl Drop for ZeroizingRowsGuard {
    fn drop(&mut self) {
        crate::explore::zeroize_rows(&mut self.0);
    }
}

struct ZeroizingTracePageGuard(crate::query_client::TracePage);

impl Drop for ZeroizingTracePageGuard {
    fn drop(&mut self) {
        crate::explore::zeroize_rows(&mut self.0.rows);
    }
}

fn serve(mut input: impl BufRead, output: &mut impl Write, tools: &Tools) -> Result<()> {
    let mut lifecycle = Lifecycle::AwaitingInitialize;
    while let Some(bytes) = frame(&mut input)? {
        let reply;
        (lifecycle, reply) = step(lifecycle, decode(&bytes), |method, params| {
            handle(method, params, tools)
        });
        if let Some(mut reply) = reply {
            let write_res = (|| -> Result<()> {
                writeln!(output, "{reply}")?;
                output.flush()?;
                Ok(())
            })();
            crate::local_raw::zeroize_json_value(&mut reply);
            write_res?;
        }
    }
    Ok(())
}

/// One stdio frame, classified before any lifecycle rule applies.
#[derive(Debug, PartialEq)]
enum Incoming {
    /// A whitespace-only line between frames.
    Blank,
    /// Malformed JSON or an oversized frame; no id can be recovered.
    Unparseable,
    /// Well-formed JSON that is not a request; carries the id if it is valid.
    Invalid(Value),
    /// A response to a request this server never sent; JSON-RPC ignores it.
    Response,
    Notification(String),
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

fn decode(bytes: &[u8]) -> Incoming {
    if !bytes.is_empty() && bytes.iter().all(u8::is_ascii_whitespace) {
        return Incoming::Blank;
    }
    let Ok(message) = crate::json_fidelity::parse_bytes(bytes) else {
        return Incoming::Unparseable;
    };
    let versioned = message.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
    let method = message.get("method");
    if versioned
        && method.is_none()
        && (message.get("result").is_some() || message.get("error").is_some())
    {
        return Incoming::Response;
    }
    match (versioned, method.and_then(Value::as_str), message.get("id")) {
        (true, Some(method), None) => Incoming::Notification(method.into()),
        (true, Some(method), Some(id)) if valid_id(id) => Incoming::Request {
            id: id.clone(),
            method: method.into(),
            params: message.get("params").cloned().unwrap_or(json!({})),
        },
        (_, _, Some(id)) if valid_id(id) => Incoming::Invalid(id.clone()),
        _ => Incoming::Invalid(Value::Null),
    }
}

/// The MCP session lifecycle. Stdio shutdown is the client closing input,
/// which ends `serve`, so it needs no state of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lifecycle {
    AwaitingInitialize,
    AwaitingInitialized,
    Ready,
}

/// Every lifecycle rule, one per arm: the next state and the reply, if any.
fn step(
    lifecycle: Lifecycle,
    incoming: Incoming,
    handle: impl FnOnce(&str, &Value) -> std::result::Result<Value, RpcError>,
) -> (Lifecycle, Option<Value>) {
    use Incoming::*;
    use Lifecycle::*;
    match (lifecycle, incoming) {
        (_, Blank | Response) => (lifecycle, None),
        (_, Unparseable) => (
            lifecycle,
            Some(rpc_error(
                Value::Null,
                rpc_failure(-32700, "Invalid or oversized JSON frame"),
            )),
        ),
        (_, Invalid(id)) => (
            lifecycle,
            Some(rpc_error(
                id,
                rpc_failure(-32600, "Invalid JSON-RPC request"),
            )),
        ),
        (AwaitingInitialized, Notification(method)) if method == "notifications/initialized" => {
            (Ready, None)
        }
        (_, Notification(_)) => (lifecycle, None),
        (AwaitingInitialize, Request { id, method, params }) if method == "initialize" => {
            match handle(&method, &params) {
                Ok(result) => (AwaitingInitialized, Some(rpc_result(id, result))),
                Err(error) => (AwaitingInitialize, Some(rpc_error(id, error))),
            }
        }
        (_, Request { id, method, .. }) if method == "initialize" => (
            lifecycle,
            Some(rpc_error(id, rpc_failure(-32600, "Already initialized"))),
        ),
        (Ready, Request { id, method, params }) => {
            (Ready, Some(rpc_reply(id, handle(&method, &params))))
        }
        (_, Request { id, method, params }) if method == "ping" => {
            (lifecycle, Some(rpc_reply(id, handle(&method, &params))))
        }
        (_, Request { id, .. }) => (
            lifecycle,
            Some(rpc_error(
                id,
                rpc_failure(-32600, "Initialize the MCP session first"),
            )),
        ),
    }
}

fn rpc_reply(id: Value, outcome: std::result::Result<Value, RpcError>) -> Value {
    match outcome {
        Ok(result) => rpc_result(id, result),
        Err(error) => rpc_error(id, error),
    }
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn handle(method: &str, params: &Value, tools: &Tools) -> std::result::Result<Value, RpcError> {
    if !params.is_object() {
        return Err(rpc_failure(-32602, "Expected object parameters"));
    }
    match method {
        "initialize" => {
            if params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .is_none()
                || !params.get("capabilities").is_some_and(Value::is_object)
                || params
                    .get("clientInfo")
                    .and_then(|v| v.get("name"))
                    .and_then(Value::as_str)
                    .is_none()
                || params
                    .get("clientInfo")
                    .and_then(|v| v.get("version"))
                    .and_then(Value::as_str)
                    .is_none()
            {
                return Err(rpc_failure(-32602, "Missing initialization fields"));
            }
            Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "gently", "version": env!("CARGO_PKG_VERSION")},
                "instructions": SERVER_INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" if params.get("cursor").is_some() => {
            Err(rpc_failure(-32602, "No tool-list cursor is available"))
        }
        "tools/list" => Ok(json!({"tools": tool_specs()})),
        "tools/call" => {
            validate_tool(params)?;
            // Execution errors belong in CallToolResult, not JSON-RPC errors. Do
            // not expose collector URLs, credentials, payloads or filter source.
            Ok(call_tool(params, tools).unwrap_or_else(|error| {
                json!({
                    "isError": true,
                    "content": [{"type": "text", "text": tool_failure(&error)}]
                })
            }))
        }
        _ => Err(rpc_failure(-32601, "Method not found")),
    }
}

// JSON Schema accepts decimal/exponent spellings of integers. Inspect the
// preserved number before converting bounded limits; f64 can round a fraction.
fn exact_integer(value: &Value) -> bool {
    let Some(number) = value.as_number() else {
        return false;
    };
    let text = number.to_string();
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => {
            let Ok(exponent) = exponent.parse::<i64>() else {
                return false;
            };
            (mantissa, exponent)
        }
        None => (text.as_str(), 0),
    };
    let fraction = mantissa
        .split_once('.')
        .map_or(0, |(_, fraction)| fraction.len());
    let Some(scale) = exponent.checked_sub(fraction as i64) else {
        return false;
    };
    if scale >= 0 {
        return true;
    }
    let digits = mantissa.bytes().filter(u8::is_ascii_digit).rev();
    digits
        .take(scale.unsigned_abs().min(usize::MAX as u64) as usize)
        .all(|digit| digit == b'0')
}

fn validate_tool(params: &Value) -> std::result::Result<(), RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or(rpc_failure(-32602, "Missing tool name"))?;
    let specs = tool_specs();
    let spec = specs
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == name)
        .ok_or(rpc_failure(-32602, "Unknown tool"))?;
    let empty = json!({});
    let args = params
        .get("arguments")
        .unwrap_or(&empty)
        .as_object()
        .ok_or(rpc_failure(-32602, "Expected object arguments"))?;
    validate_arguments(&spec["inputSchema"], args)?;
    if matches!(
        name,
        "get_trace"
            | "get_trace_page"
            | "list_turns"
            | "get_turn"
            | "session_overview"
            | "get_waterfall"
            | "get_span_context"
            | "list_subagents"
            | "files_touched"
            | "compare_turns"
    ) && !args.contains_key("trace_id")
        && !args.contains_key("session_id")
    {
        return Err(rpc_failure(
            -32602,
            "Missing required tool argument: trace_id or session_id",
        ));
    }
    if name == "get_turn" && !args.contains_key("turn_id") && !args.contains_key("ordinal") {
        return Err(rpc_failure(
            -32602,
            "Missing required tool argument: turn_id or ordinal",
        ));
    }
    if name == "search_content" {
        let has_query = args.contains_key("query");
        let has_queries = args.contains_key("queries");
        if has_query == has_queries {
            return Err(rpc_failure(
                -32602,
                "Provide exactly one of query or queries",
            ));
        }
    }
    Ok(())
}

fn validate_value(key: &str, value: &Value, property: &Value) -> std::result::Result<(), RpcError> {
    let valid = match property["type"].as_str() {
        Some("string") => value.as_str().is_some(),
        Some("boolean") => value.is_boolean(),
        Some("integer") => value.as_f64().is_some_and(|v| {
            v.is_finite()
                && exact_integer(value)
                && property
                    .get("minimum")
                    .and_then(Value::as_f64)
                    .is_none_or(|min| v >= min)
                && property
                    .get("maximum")
                    .and_then(Value::as_f64)
                    .is_none_or(|max| v <= max)
        }),
        Some("array") => {
            let Some(arr) = value.as_array() else {
                return Err(rpc_failure(
                    -32602,
                    format!("Invalid {key}: expected {}", expected(property)),
                ));
            };
            let min_ok = property
                .get("minItems")
                .and_then(Value::as_u64)
                .is_none_or(|min| arr.len() as u64 >= min);
            let max_ok = property
                .get("maxItems")
                .and_then(Value::as_u64)
                .is_none_or(|max| arr.len() as u64 <= max);
            if !min_ok || !max_ok {
                return Err(rpc_failure(
                    -32602,
                    format!("Invalid {key}: expected {}", expected(property)),
                ));
            }
            if let Some(items_schema) = property.get("items") {
                for item in arr {
                    validate_value(key, item, items_schema)?;
                }
            }
            true
        }
        _ => return Err(rpc_failure(-32603, "Unsupported tool schema")),
    };
    if !valid
        || property
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|v| !v.contains(value))
    {
        return Err(rpc_failure(
            -32602,
            format!("Invalid {key}: expected {}", expected(property)),
        ));
    }
    Ok(())
}

// Messages may name schema keys and constraints; never echo caller-chosen keys.
fn validate_arguments(
    schema: &Value,
    args: &serde_json::Map<String, Value>,
) -> std::result::Result<(), RpcError> {
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !args.contains_key(key) {
                return Err(rpc_failure(
                    -32602,
                    format!("Missing required tool argument: {key}"),
                ));
            }
        }
    }
    for (key, value) in args {
        let property = schema["properties"]
            .get(key)
            .ok_or(rpc_failure(-32602, "Unknown tool argument"))?;
        validate_value(key, value, property)?;
    }
    Ok(())
}

fn expected(property: &Value) -> String {
    match property["type"].as_str() {
        Some("integer") => match (property.get("minimum"), property.get("maximum")) {
            (Some(min), Some(max)) => format!("integer from {min} to {max}"),
            (Some(min), None) => format!("integer of at least {min}"),
            (None, Some(max)) => format!("integer of at most {max}"),
            (None, None) => "integer".into(),
        },
        Some("array") => match (property.get("minItems"), property.get("maxItems")) {
            (Some(min), Some(max)) => format!("array of {min} to {max} items"),
            (Some(min), None) => format!("array of at least {min} items"),
            (None, Some(max)) => format!("array of at most {max} items"),
            (None, None) => "array".into(),
        },
        Some("boolean") => "boolean".into(),
        _ if property.get("enum").is_some() => format!("one of {}", property["enum"]),
        _ => "string".into(),
    }
}

fn classify_jq_error(err: anyhow::Error) -> anyhow::Error {
    let msg = err.to_string();
    if msg.contains("jq parse failed") {
        err.context(ToolFailure::FilterParse)
    } else if msg.contains("jq compile failed") {
        err.context(ToolFailure::FilterCompile)
    } else if msg.contains("jq execution failed") {
        err.context(ToolFailure::FilterRuntime)
    } else if msg.contains("exceeds jq worker input limit") {
        err.context(ToolFailure::FilterInputTooLarge)
    } else {
        err.context(ToolFailure::Filter)
    }
}

fn call_tool(params: &Value, tools: &Tools) -> Result<Value> {
    let (client, rt) = (tools.client, tools.runtime);
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    if name == "get_waterfall" {
        let trace_id = rt.block_on(crate::explore::resolve_trace_id(
            client,
            str_arg(&args, "trace_id").as_deref(),
            str_arg(&args, "session_id").as_deref(),
        ))?;
        let turn_id = if str_arg(&args, "turn_id").is_some() || int_arg(&args, "ordinal").is_some()
        {
            Some(rt.block_on(crate::explore::resolve_turn_id(
                client,
                &trace_id,
                str_arg(&args, "turn_id").as_deref(),
                int_arg(&args, "ordinal"),
            ))?)
        } else {
            None
        };
        let text = rt.block_on(crate::explore::get_waterfall(
            client,
            &trace_id,
            turn_id.as_deref(),
        ))?;
        anyhow::ensure!(
            text.len() <= MAX_TOOL_RESULT_BYTES,
            ToolFailure::ResultTooLarge(text.len())
        );
        return Ok(json!({
            "isError": false,
            "content": [{"type": "text", "text": text}]
        }));
    }

    let jq = str_arg(&args, "jq");
    let compact = str_arg(&args, "view").as_deref() == Some("compact");
    let raw = raw_arg(&args);
    if name == "search_spans" && raw == RawMode::Resolve && str_arg(&args, "query").is_some() {
        anyhow::bail!(crate::explore::ExploreError::MetadataQueryWithRaw);
    }
    if raw == RawMode::Resolve || matches!(name, "files_touched" | "search_content") {
        client.check_raw(RawMode::Resolve)?;
    }
    let payload: Value = match name {
        "list_traces" | "sessions" => {
            let (since, until) = crate::explore::resolve_time_bounds(
                str_arg(&args, "last").as_deref(),
                str_arg(&args, "since").as_deref(),
                str_arg(&args, "until").as_deref(),
            )?;
            let f = TraceFilters {
                limit: limit_arg(&args),
                offset: u32_arg(&args, "offset"),
                harness: str_arg(&args, "harness"),
                session_id: str_arg(&args, "session_id"),
                device_id: str_arg(&args, "device_id"),
                cwd: str_arg(&args, "cwd"),
                model: str_arg(&args, "model"),
                has_errors: bool_arg(&args, "has_errors"),
                min_turns: u32_arg(&args, "min_turns"),
                since,
                until,
                order: str_arg(&args, "order"),
            };
            serde_json::to_value(rt.block_on(client.traces(&f))?)?
        }
        "get_trace" => {
            let trace_id = rt.block_on(crate::explore::resolve_trace_id(
                client,
                str_arg(&args, "trace_id").as_deref(),
                str_arg(&args, "session_id").as_deref(),
            ))?;
            let rows = ZeroizingRowsGuard(rt.block_on(client.trace(&trace_id, raw_arg(&args)))?);
            if compact {
                Value::Array(rows.0.iter().map(crate::explore::compact_span).collect())
            } else {
                serde_json::to_value(&rows.0)?
            }
        }
        "get_trace_page" => {
            let trace_id = rt.block_on(crate::explore::resolve_trace_id(
                client,
                str_arg(&args, "trace_id").as_deref(),
                str_arg(&args, "session_id").as_deref(),
            ))?;
            let page = ZeroizingTracePageGuard(rt.block_on(client.trace_page(
                &trace_id,
                None,
                str_arg(&args, "cursor").as_deref(),
                limit_arg(&args),
                raw_arg(&args),
            ))?);
            if compact {
                json!({
                    "rows": page.0.rows.iter().map(crate::explore::compact_span).collect::<Vec<_>>(),
                    "next_cursor": page.0.next_cursor,
                    "complete": page.0.complete,
                })
            } else {
                serde_json::to_value(&page.0)?
            }
        }
        "get_turn" => {
            let trace_id = rt.block_on(crate::explore::resolve_trace_id(
                client,
                str_arg(&args, "trace_id").as_deref(),
                str_arg(&args, "session_id").as_deref(),
            ))?;
            let turn_id = rt.block_on(crate::explore::resolve_turn_id(
                client,
                &trace_id,
                str_arg(&args, "turn_id").as_deref(),
                int_arg(&args, "ordinal"),
            ))?;
            let page = ZeroizingTracePageGuard(rt.block_on(client.trace_page(
                &trace_id,
                Some(&turn_id),
                str_arg(&args, "cursor").as_deref(),
                limit_arg(&args),
                raw_arg(&args),
            ))?);
            if compact {
                json!({
                    "rows": page.0.rows.iter().map(crate::explore::compact_span).collect::<Vec<_>>(),
                    "next_cursor": page.0.next_cursor,
                    "complete": page.0.complete,
                })
            } else {
                serde_json::to_value(&page.0)?
            }
        }
        "list_turns" => {
            let trace_id = rt.block_on(crate::explore::resolve_trace_id(
                client,
                str_arg(&args, "trace_id").as_deref(),
                str_arg(&args, "session_id").as_deref(),
            ))?;
            let (since, until) = crate::explore::resolve_time_bounds(
                str_arg(&args, "last").as_deref(),
                str_arg(&args, "since").as_deref(),
                str_arg(&args, "until").as_deref(),
            )?;
            let f = TurnFilters {
                since,
                until,
                limit: limit_arg(&args),
                order: str_arg(&args, "order"),
            };
            serde_json::to_value(rt.block_on(client.turns(&trace_id, &f))?)?
        }
        "search_spans" => {
            if let Some(raw_query) = str_arg(&args, "query") {
                if raw == RawMode::Resolve {
                    anyhow::bail!(crate::explore::ExploreError::MetadataQueryWithRaw);
                }
                let query = crate::explore::validate_search_query(&raw_query)?;
                let filters = span_filters(&args)?;
                let limit = filters.limit.unwrap_or(20).clamp(1, 100) as usize;
                let include_hooks = bool_arg(&args, "include_hooks").unwrap_or(false);
                let req = crate::explore::ContentSearchRequest {
                    query,
                    regex: false,
                    case_sensitive: false,
                    trace_id: filters.trace_id.clone(),
                    session_id: filters.session_id.clone(),
                    harness: filters.harness.clone(),
                    cwd: str_arg(&args, "cwd"),
                    tool_name: filters.tool_name.clone(),
                    tool_category: filters.tool_category.clone(),
                    status: filters.status.clone(),
                    since: filters.since.clone(),
                    until: filters.until.clone(),
                    limit,
                    max_spans: 1000,
                };
                rt.block_on(client.search_metadata(
                    &req,
                    filters.turn_id.as_deref(),
                    filters.name.as_deref(),
                    filters.kind.as_deref(),
                    filters.offset,
                    filters.order.as_deref(),
                    include_hooks,
                ))?
            } else {
                let filters = span_filters(&args)?;
                let raw_mode = raw_arg(&args);
                let cwd_filter = str_arg(&args, "cwd");
                let fetch_mode = if cwd_filter.is_some() {
                    RawMode::Metadata
                } else {
                    raw_mode
                };
                let mut rows = ZeroizingRowsGuard(rt.block_on(client.spans(&filters, fetch_mode))?);
                if let Some(cwd_sub) = cwd_filter {
                    let needle = cwd_sub.to_ascii_lowercase();
                    rows.0.retain_mut(|r| {
                        let keep = r
                            .resource_attr("gently.cwd")
                            .is_some_and(|c| c.to_ascii_lowercase().contains(&needle));
                        if !keep {
                            if let Some(a) = r.attrs_json.as_mut() {
                                zeroize::Zeroize::zeroize(a);
                            }
                        }
                        keep
                    });
                    if raw_mode == RawMode::Resolve && !rows.0.is_empty() {
                        rt.block_on(client.resolve_rows(&mut rows.0, RawMode::Resolve))?;
                    }
                }
                if compact {
                    Value::Array(rows.0.iter().map(crate::explore::compact_span).collect())
                } else {
                    serde_json::to_value(&rows.0)?
                }
            }
        }
        "trace_stats" => {
            let trace_id =
                if str_arg(&args, "trace_id").is_some() || str_arg(&args, "session_id").is_some() {
                    Some(rt.block_on(crate::explore::resolve_trace_id(
                        client,
                        str_arg(&args, "trace_id").as_deref(),
                        str_arg(&args, "session_id").as_deref(),
                    ))?)
                } else {
                    None
                };
            let f = StatsFilters {
                trace_id,
                turn_id: str_arg(&args, "turn_id"),
            };
            serde_json::to_value(rt.block_on(client.stats(&f))?)?
        }
        "token_usage" => {
            let prices = crate::usage_report::price_table(tools.state_dir, None)?;
            let report = rt.block_on(crate::usage_report::report(
                client,
                &usage_filters(&args)?,
                prices.as_ref(),
            ))?;
            crate::usage_report::with_capture_hint(report.to_json()?, tools.capture_usage)
        }
        "session_overview" => {
            let trace_id = rt.block_on(crate::explore::resolve_trace_id(
                client,
                str_arg(&args, "trace_id").as_deref(),
                str_arg(&args, "session_id").as_deref(),
            ))?;
            rt.block_on(crate::explore::session_overview(
                client,
                tools.state_dir,
                &trace_id,
                raw_arg(&args),
            ))?
        }
        "list_errors" => {
            let f = span_filters(&args)?;
            rt.block_on(crate::explore::list_errors(client, f, raw_arg(&args)))?
        }
        "get_span_context" => {
            let trace_id = rt.block_on(crate::explore::resolve_trace_id(
                client,
                str_arg(&args, "trace_id").as_deref(),
                str_arg(&args, "session_id").as_deref(),
            ))?;
            let span_id = str_arg(&args, "span_id").unwrap_or_default();
            let window = u32_arg(&args, "window").unwrap_or(3) as usize;
            rt.block_on(crate::explore::get_span_context(
                client,
                &trace_id,
                &span_id,
                window,
                raw_arg(&args),
            ))?
        }
        "list_subagents" => {
            let trace_id = rt.block_on(crate::explore::resolve_trace_id(
                client,
                str_arg(&args, "trace_id").as_deref(),
                str_arg(&args, "session_id").as_deref(),
            ))?;
            rt.block_on(crate::explore::list_subagents(client, &trace_id))?
        }
        "files_touched" => {
            let trace_id = rt.block_on(crate::explore::resolve_trace_id(
                client,
                str_arg(&args, "trace_id").as_deref(),
                str_arg(&args, "session_id").as_deref(),
            ))?;
            let turn_id =
                if str_arg(&args, "turn_id").is_some() || int_arg(&args, "ordinal").is_some() {
                    Some(rt.block_on(crate::explore::resolve_turn_id(
                        client,
                        &trace_id,
                        str_arg(&args, "turn_id").as_deref(),
                        int_arg(&args, "ordinal"),
                    ))?)
                } else {
                    None
                };
            rt.block_on(crate::explore::files_touched(
                client,
                &trace_id,
                turn_id.as_deref(),
            ))?
        }
        "search_content" => {
            let (since, until) = crate::explore::resolve_time_bounds(
                str_arg(&args, "last").as_deref(),
                str_arg(&args, "since").as_deref(),
                str_arg(&args, "until").as_deref(),
            )?;
            if let Some(cat) = str_arg(&args, "tool_category") {
                crate::explore::validate_tool_category(&cat)?;
            }
            let normalized_status =
                crate::explore::normalize_status_filter(str_arg(&args, "status").as_deref())?;
            let regex_arg = bool_arg(&args, "regex");
            let is_regex = regex_arg.unwrap_or(false);
            let case_sensitive = bool_arg(&args, "case_sensitive").unwrap_or(false);
            let mode = str_arg(&args, "mode");
            let use_semantic = mode.as_deref() == Some("semantic");
            if !use_semantic
                && (args.get("shards_only").is_some()
                    || args.get("rerank").is_some()
                    || args.get("index_new").is_some())
            {
                anyhow::bail!(
                    crate::semantic_client::SemanticFailure::InvalidModeCombination(
                        "shards_only, rerank, and index_new are only valid when mode='semantic'",
                    )
                );
            }
            if mode.as_deref() == Some("literal") && is_regex {
                anyhow::bail!(
                    crate::semantic_client::SemanticFailure::InvalidModeCombination(
                        "mode='literal' cannot be combined with regex=true",
                    )
                );
            }
            if mode.as_deref() == Some("regex") && regex_arg == Some(false) {
                anyhow::bail!(
                    crate::semantic_client::SemanticFailure::InvalidModeCombination(
                        "mode='regex' cannot be combined with regex=false",
                    )
                );
            }
            if use_semantic && (is_regex || case_sensitive) {
                anyhow::bail!(
                    crate::semantic_client::SemanticFailure::InvalidModeCombination(
                        "semantic search in mode='semantic' cannot be combined with regex=true or case_sensitive=true",
                    )
                );
            }
            let batch_queries: Option<Vec<String>> = match args.get("queries") {
                None | Some(Value::Null) => None,
                Some(Value::Array(arr)) => {
                    anyhow::ensure!(!arr.is_empty(), crate::explore::ExploreError::EmptyQuery);
                    anyhow::ensure!(arr.len() <= 20, "queries accepts at most 20 queries");
                    let mut parsed = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("queries must contain only strings"))?;
                        parsed.push(crate::explore::validate_search_query(s)?);
                    }
                    Some(parsed)
                }
                Some(_) => anyhow::bail!("queries must be an array of 1 to 20 strings"),
            };
            if let Some(queries) = batch_queries {
                if use_semantic {
                    let semantic_client =
                        crate::semantic_client::SemanticClient::from_config(tools.config)?;
                    let batch_specs: Vec<crate::semantic::SemanticBatchQuery> = queries
                        .into_iter()
                        .map(|query| crate::semantic::SemanticBatchQuery {
                            id: None,
                            query,
                            expected_trace_id: None,
                            expected_cwd: None,
                            expected_terms: Vec::new(),
                            harness: None,
                            cwd: None,
                            tool_name: None,
                            tool_category: None,
                            status: None,
                            since: None,
                            until: None,
                        })
                        .collect();
                    let req = crate::semantic::SemanticBatchRequest {
                        queries: batch_specs,
                        trace_id: str_arg(&args, "trace_id"),
                        session_id: str_arg(&args, "session_id"),
                        harness: str_arg(&args, "harness"),
                        cwd: str_arg(&args, "cwd"),
                        tool_name: str_arg(&args, "tool_name"),
                        tool_category: str_arg(&args, "tool_category"),
                        status: normalized_status.clone(),
                        since,
                        until,
                        limit: limit_arg(&args).unwrap_or(20) as usize,
                        max_spans: u32_arg(&args, "max_spans").unwrap_or(200),
                        rerank: bool_arg(&args, "rerank").unwrap_or(true),
                        shards_only: bool_arg(&args, "shards_only").unwrap_or(false),
                        index_new: bool_arg(&args, "index_new").unwrap_or(false),
                    };
                    rt.block_on(crate::semantic::search_semantic_batch(
                        tools.config,
                        client,
                        &semantic_client,
                        &req,
                    ))?
                } else {
                    let req = crate::explore::ContentSearchRequest {
                        query: queries[0].clone(),
                        regex: is_regex || mode.as_deref() == Some("regex"),
                        case_sensitive,
                        trace_id: str_arg(&args, "trace_id"),
                        session_id: str_arg(&args, "session_id"),
                        harness: str_arg(&args, "harness"),
                        cwd: str_arg(&args, "cwd"),
                        tool_name: str_arg(&args, "tool_name"),
                        tool_category: str_arg(&args, "tool_category"),
                        status: normalized_status.clone(),
                        since,
                        until,
                        limit: limit_arg(&args).unwrap_or(20) as usize,
                        max_spans: u32_arg(&args, "max_spans").unwrap_or(200),
                    };
                    rt.block_on(crate::explore::search_content_live_batch(
                        client, &req, &queries,
                    ))?
                }
            } else {
                let query = crate::explore::validate_search_query(
                    &str_arg(&args, "query").unwrap_or_default(),
                )?;
                if use_semantic {
                    let semantic_client =
                        crate::semantic_client::SemanticClient::from_config(tools.config)?;
                    let req = crate::semantic::SemanticSearchRequest {
                        query,
                        trace_id: str_arg(&args, "trace_id"),
                        session_id: str_arg(&args, "session_id"),
                        harness: str_arg(&args, "harness"),
                        cwd: str_arg(&args, "cwd"),
                        tool_name: str_arg(&args, "tool_name"),
                        tool_category: str_arg(&args, "tool_category"),
                        status: normalized_status.clone(),
                        since,
                        until,
                        limit: limit_arg(&args).unwrap_or(20) as usize,
                        max_spans: u32_arg(&args, "max_spans").unwrap_or(200),
                        rerank: bool_arg(&args, "rerank").unwrap_or(true),
                        shards_only: bool_arg(&args, "shards_only").unwrap_or(false),
                        index_new: bool_arg(&args, "index_new").unwrap_or(false),
                    };
                    rt.block_on(crate::semantic::search_semantic(
                        tools.config,
                        client,
                        &semantic_client,
                        &req,
                    ))?
                } else {
                    let req = crate::explore::ContentSearchRequest {
                        query,
                        regex: is_regex || mode.as_deref() == Some("regex"),
                        case_sensitive,
                        trace_id: str_arg(&args, "trace_id"),
                        session_id: str_arg(&args, "session_id"),
                        harness: str_arg(&args, "harness"),
                        cwd: str_arg(&args, "cwd"),
                        tool_name: str_arg(&args, "tool_name"),
                        tool_category: str_arg(&args, "tool_category"),
                        status: normalized_status.clone(),
                        since,
                        until,
                        limit: limit_arg(&args).unwrap_or(20) as usize,
                        max_spans: u32_arg(&args, "max_spans").unwrap_or(200),
                    };
                    rt.block_on(crate::explore::search_content_live(client, &req))?
                }
            }
        }
        "compare_turns" => {
            let trace_id = rt.block_on(crate::explore::resolve_trace_id(
                client,
                str_arg(&args, "trace_id").as_deref(),
                str_arg(&args, "session_id").as_deref(),
            ))?;
            let turn_a = rt.block_on(resolve_turn_selector(
                client,
                &trace_id,
                &str_arg(&args, "turn_a").unwrap_or_default(),
            ))?;
            let turn_b = rt.block_on(resolve_turn_selector(
                client,
                &trace_id,
                &str_arg(&args, "turn_b").unwrap_or_default(),
            ))?;
            rt.block_on(crate::explore::compare_turns(
                client, &trace_id, &turn_a, &turn_b,
            ))?
        }
        "response_fields" => response_fields(str_arg(&args, "tool").as_deref())?,
        "span_attr_keys" => {
            let rows = rt.block_on(client.spans(&span_filters(&args)?, RawMode::Metadata))?;
            span_attr_keys(&rows)
        }
        other => anyhow::bail!("unknown tool: {other}"),
    };
    let mut payload = mcp_jq::apply(payload, jq.as_deref()).map_err(classify_jq_error)?;
    let text = bounded_text(&payload);
    crate::local_raw::zeroize_json_value(&mut payload);
    let text = text?;

    // MCP tool results return content blocks; embed compact JSON to maximize context efficiency.
    Ok(json!({
        "isError": false,
        "content": [{"type": "text", "text": text}]
    }))
}

async fn resolve_turn_selector(
    client: &QueryClient,
    trace_id: &str,
    selector: &str,
) -> Result<String> {
    if let Ok(ord) = selector.trim().parse::<i64>() {
        crate::explore::resolve_turn_id(client, trace_id, None, Some(ord)).await
    } else {
        crate::explore::resolve_turn_id(client, trace_id, Some(selector), None).await
    }
}

/// One tool result is at most this many bytes of text. `get_trace` can
/// assemble far more (up to 32 MiB of rows) than a client can use in context.
const MAX_TOOL_RESULT_BYTES: usize = 8 * 1024 * 1024;

fn bounded_text(payload: &Value) -> Result<String> {
    let mut text = zeroize::Zeroizing::new(serde_json::to_string(payload)?);
    anyhow::ensure!(
        text.len() <= MAX_TOOL_RESULT_BYTES,
        ToolFailure::ResultTooLarge(text.len())
    );
    Ok(std::mem::take(&mut *text))
}

fn str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn int_arg(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_f64).map(|v| v as i64)
}

fn u32_arg(args: &Value, key: &str) -> Option<u32> {
    args.get(key).and_then(Value::as_f64).map(|v| v as u32)
}

/// `raw: 1` asks for decrypted raw values; anything else is metadata only.
fn raw_arg(args: &Value) -> RawMode {
    if args.get("raw").and_then(Value::as_f64) == Some(1.0) {
        RawMode::Resolve
    } else {
        RawMode::Metadata
    }
}

fn limit_arg(args: &Value) -> Option<u32> {
    u32_arg(args, "limit")
}

/// Groups an agent can hold in context; jq or a larger limit asks for more.
const DEFAULT_USAGE_GROUPS: u32 = 20;

fn usage_filters(args: &Value) -> Result<crate::usage_report::UsageFilters> {
    let (since, until) = match u32_arg(args, "last_days") {
        Some(days) => {
            let now = crate::explore::now_unix_nanos();
            let since = Some(crate::usage_report::since_last(&format!("{days}d"), now)?);
            let (_, until) =
                crate::explore::resolve_time_bounds(None, None, str_arg(args, "until").as_deref())?;
            (since, until)
        }
        None => crate::explore::resolve_time_bounds(
            str_arg(args, "last").as_deref(),
            str_arg(args, "since").as_deref(),
            str_arg(args, "until").as_deref(),
        )?,
    };
    Ok(crate::usage_report::UsageFilters {
        group_by: str_arg(args, "group_by")
            .map(|by| by.split(',').map(|d| d.trim().to_string()).collect())
            .unwrap_or_else(|| vec!["model".into()]),
        since,
        until,
        harness: str_arg(args, "harness"),
        session_id: str_arg(args, "session_id"),
        trace_id: str_arg(args, "trace_id"),
        turn_id: str_arg(args, "turn_id"),
        model: str_arg(args, "model"),
        agent: str_arg(args, "agent"),
        cwd: str_arg(args, "cwd"),
        order: str_arg(args, "order"),
        limit: Some(limit_arg(args).unwrap_or(DEFAULT_USAGE_GROUPS)),
    })
}

fn span_filters(args: &Value) -> Result<SpanFilters> {
    let (since, until) = crate::explore::resolve_time_bounds(
        str_arg(args, "last").as_deref(),
        str_arg(args, "since").as_deref(),
        str_arg(args, "until").as_deref(),
    )?;
    if let Some(cat) = str_arg(args, "tool_category").as_deref() {
        crate::explore::validate_tool_category(cat)?;
    }
    let normalized_status =
        crate::explore::normalize_status_filter(str_arg(args, "status").as_deref())?;
    Ok(SpanFilters {
        trace_id: str_arg(args, "trace_id"),
        turn_id: str_arg(args, "turn_id"),
        session_id: str_arg(args, "session_id"),
        harness: str_arg(args, "harness"),
        tool_name: str_arg(args, "tool_name"),
        tool_category: str_arg(args, "tool_category"),
        name: str_arg(args, "name"),
        status: normalized_status,
        kind: str_arg(args, "kind"),
        since,
        until,
        limit: limit_arg(args),
        offset: u32_arg(args, "offset"),
        order: str_arg(args, "order"),
    })
}

const USAGE_SUMMARY_NOTE: &str = "usage is null when no API usage was recorded, else {calls, input_tokens (uncached), cache_read_tokens, cache_write_tokens, output_tokens (includes reasoning_tokens), reasoning_tokens, prompt_tokens_max}";

fn response_fields(tool: Option<&str>) -> Result<Value> {
    let all = json!({
        "list_traces": {
            "fields": ["trace_id", "session_id", "harness", "device_id", "cwd", "models", "start", "last_activity", "duration_ms", "span_count", "tool_count", "error_count", "turn_count", "subagent_count", "usage"],
            "notes": [USAGE_SUMMARY_NOTE],
            "jq_examples": [
                "map({session_id, harness, cwd, last_activity})",
                "map(select(.error_count > 0) | {trace_id, cwd, error_count})",
                "map(select(.usage) | {session_id, cache_read: .usage.cache_read_tokens})"
            ]
        },
        "sessions": {
            "fields": ["trace_id", "session_id", "harness", "device_id", "cwd", "models", "start", "last_activity", "duration_ms", "span_count", "tool_count", "error_count", "turn_count", "subagent_count", "usage"],
            "notes": [USAGE_SUMMARY_NOTE],
            "jq_examples": [
                "map({session_id, harness, cwd, last_activity})",
                "map(select(.error_count > 0) | {trace_id, cwd, error_count})",
                "map(select(.usage) | {session_id, cache_read: .usage.cache_read_tokens})"
            ]
        },
        "get_trace": {
            "fields": ["span_id", "trace_id", "parent_span_id", "name", "kind", "start_unix_nano", "end_unix_nano", "status", "session_id", "harness", "tool_name", "tool_use_id", "turn_id", "resource_json", "attrs_json", "effective_start_unix_nano", "effective_end_unix_nano"],
            "notes": ["with view=\"compact\", returns flat attrs/resource maps, start_iso, duration_ms, and tool_category instead of double-encoded OTLP blobs"],
            "jq_examples": [
                "map({name, tool_name, status})",
                "map(select(.tool_name == \"Bash\") | {name, start_unix_nano})"
            ]
        },
        "search_spans": {
            "fields": ["span_id", "trace_id", "parent_span_id", "name", "kind", "start_unix_nano", "end_unix_nano", "status", "session_id", "harness", "tool_name", "tool_use_id", "turn_id", "resource_json", "attrs_json", "effective_start_unix_nano", "effective_end_unix_nano"],
            "notes": ["supports comma lists and * wildcards on tool_name/name, cross-harness tool_category, last/ISO-8601 time bounds, view=\"compact\", and query (direct collector/D1 public span-metadata search returning {indexed, scope, source, query, match_count, matches} without raw decryption; excludes hook:* plumbing by default unless include_hooks=true)"],
            "jq_examples": [
                "map({name, tool_name, status})",
                "map(select(.tool_category == \"shell\") | {name, duration_ms})"
            ]
        },
        "get_trace_page": {
            "fields": ["rows", "next_cursor", "complete"],
            "notes": ["rows have get_trace fields (or flat compact fields when view=\"compact\"); pass next_cursor back until complete is true"],
            "jq_examples": [
                ".rows | map({name, tool_name, status})",
                "{next_cursor, complete}"
            ]
        },
        "get_turn": {
            "fields": ["rows", "next_cursor", "complete"],
            "notes": ["accepts turn_id or ordinal (1-based, or negative like -1 for latest turn) and trace_id or session_id"],
            "jq_examples": [
                ".rows | map({name, tool_name, status})",
                "{next_cursor, complete}"
            ]
        },
        "list_turns": {
            "fields": ["turn_id", "turn_span_id", "name", "parent_span_id", "ordinal", "start", "end", "span_count", "tool_count", "error_count", "prompt_bytes", "usage"],
            "notes": ["turn_span_id, name and ordinal are null for turns known only from hook receipts", USAGE_SUMMARY_NOTE],
            "jq_examples": [
                "map(select(.error_count > 0) | {turn_id, ordinal, error_count})",
                "max_by(.span_count)",
                "map(select(.usage)) | max_by(.usage.prompt_tokens_max) | {turn_id, ordinal, usage}"
            ]
        },
        "token_usage": {
            "fields": ["group_by", "groups", "totals", "truncated", "recorded", "pricing", "note"],
            "notes": [
                "each group has its group_by columns (session: trace_id, session_id; turn: trace_id, turn_id; agent: agent_id, agent_type; others: their own name) and the totals fields",
                "totals fields: calls, reported_calls, error_calls, input_tokens (uncached), cache_read_tokens, cache_write_tokens (= cache_write_5m_tokens + cache_write_1h_tokens + any without a TTL), output_tokens (includes reasoning_tokens), reasoning_tokens, prompt_tokens (input + cache read + cache write), prompt_tokens_max, calls_over_100k, calls_over_200k, calls_over_500k, first, last, and with a price table estimated_usd, unpriced_calls, unpriced_tokens",
                "estimated_usd is null for any group or total that includes a model with no configured price (unpriced_calls and unpriced_tokens say how much); a null is never a partial sum, and order=cost puts null groups last",
                "usage_capture = \"off\" with usage_capture_note: this device does not read Claude Code transcripts, so Claude sessions captured here have no usage; the note says how to turn it on (Codex usage is unaffected)",
                "one row per API response: the same response recorded in two sessions counts once",
                "recorded false (with a note) means no usage was ever captured: zeros are not data",
                "turn_id null groups calls that carry no turn"
            ],
            "jq_examples": [
                ".totals | {calls, input_tokens, cache_read_tokens, cache_write_tokens, output_tokens}",
                ".groups | map({model, calls, cache_read_tokens, calls_over_200k})"
            ]
        },
        "trace_stats": {
            "fields": ["tool_name", "span_count", "error_count", "avg_duration_ms"],
            "jq_examples": [
                "map(select(.error_count > 0) | {tool_name, error_count})"
            ]
        },
        "span_attr_keys": {
            "fields": ["span_attrs", "resource_attrs", "spans_scanned"],
            "jq_examples": [
                "{span_attrs, resource_attrs}"
            ]
        },
        "session_overview": {
            "fields": ["trace_id", "session_id", "harness", "cwd", "models", "start_iso", "end_iso", "duration_ms", "span_count", "turn_count", "subagent_count", "error_count", "top_tools", "usage", "subagents", "errors", "turns"],
            "notes": ["with raw=1, each turn includes prompt_preview and response_preview when raw resolution is enabled"],
            "jq_examples": [
                "{cwd, harness, duration_ms, error_count, turns: (.turns | map({ordinal, tools, error_count, prompt_preview}))}"
            ]
        },
        "get_waterfall": {
            "fields": ["text"],
            "notes": ["returns plain ASCII waterfall text directly rather than JSON"],
            "jq_examples": []
        },
        "list_errors": {
            "fields": ["count", "errors"],
            "notes": ["each error carries span_id, trace_id, session_id, turn_id, harness, tool_name, tool_category, start_iso, duration_ms, cwd, and previews when raw=1"],
            "jq_examples": [
                ".errors | map({trace_id, tool_name, start_iso, tool_error_preview})"
            ]
        },
        "get_span_context": {
            "fields": ["trace_id", "ancestors", "before", "span", "after"],
            "notes": ["returns parent chain and neighboring spans in compact decoded form"],
            "jq_examples": [
                "{ancestors, span: {name: .span.name, status: .span.status, attrs: .span.attrs}}"
            ]
        },
        "list_subagents": {
            "fields": ["trace_id", "count", "subagents"],
            "notes": ["each subagent has agent_id, agent_type, span_id, turn_id, status, start_iso, end_iso, duration_ms, span_count, tool_count, error_count"],
            "jq_examples": [
                ".subagents | map({agent_id, agent_type, duration_ms, tool_count, error_count})"
            ]
        },
        "files_touched": {
            "fields": ["trace_id", "turn_id", "total_files", "files"],
            "notes": ["decrypts tool inputs locally (reader must be enabled); each file entry has path, actions, tools, count"],
            "jq_examples": [
                ".files | map(select(.actions | index(\"write\")) | .path)"
            ]
        },
        "search_content": {
            "fields": ["mode", "source", "query", "model_id", "dim", "rerank_model", "low_confidence", "max_rerank_prob", "spans_scanned", "scanned_spans", "shards_searched", "total_shards", "newly_indexed", "unindexed_live_docs", "skipped_short", "skipped_duplicates", "watermark_oldest_iso", "watermark_newest_iso", "coverage_complete", "match_count", "matches", "query_count", "results"],
            "notes": [
                "mode='literal'|'regex' runs bounded live local decryption in RAM (returning spans_scanned); mode='semantic' uses local MTPLX 0.6B embeddings + top-20 full-doc reranker confidence gate (low_confidence=true when max rerank_prob < 0.5) and GSV2 age-sealed vector shards (index_new defaults false for read-only MCP calls)",
                "pass queries=[...] (1-20 strings, mutually exclusive with query) to run a batch against one Touch ID prompt and return {query_count, results}",
                "every mode requires enabled reader permission and decrypts only in RAM via explicit Touch ID / reader identity (zero plaintext in broker RAM or SQLite)"
            ],
            "jq_examples": [
                ".matches | map({trace_id, turn_id, doc_kind, cosine_score, rerank_prob, start_iso, snippet})"
            ]
        },
        "compare_turns": {
            "fields": ["trace_id", "turn_a", "turn_b", "delta", "tool_diff"],
            "notes": ["turn_a and turn_b accept turn_id or ordinal (positive 1-based or negative like -1 for latest)"],
            "jq_examples": [
                "{delta, tool_diff: (.tool_diff | map(select(.delta != 0)))}"
            ]
        }
    });

    match tool {
        Some(name) => all
            .get(name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown response field target: {name}")),
        None => Ok(all),
    }
}

fn span_attr_keys(rows: &[crate::query_client::SpanRow]) -> Value {
    let mut span_attrs = BTreeSet::new();
    let mut resource_attrs = BTreeSet::new();
    for row in rows {
        collect_attr_keys(row.attrs_json.as_deref(), &mut span_attrs);
        collect_attr_keys(row.resource_json.as_deref(), &mut resource_attrs);
    }
    json!({
        "span_attrs": span_attrs.into_iter().collect::<Vec<_>>(),
        "resource_attrs": resource_attrs.into_iter().collect::<Vec<_>>(),
        "spans_scanned": rows.len(),
    })
}

fn collect_attr_keys(blob: Option<&str>, keys: &mut BTreeSet<String>) {
    let Some(blob) = blob else { return };
    let Ok(attrs) = crate::json_fidelity::parse(blob) else {
        return;
    };
    let Some(attrs) = attrs.as_array() else {
        return;
    };
    keys.extend(
        attrs
            .iter()
            .filter_map(|kv| kv.get("key").and_then(Value::as_str).map(str::to_string)),
    );
}

fn tool_specs() -> Value {
    json!([
        {
            "name": "list_traces",
            "description": "List harness sessions/traces with cwd, models, duration, counts, and usage; newest first by default. Start here to narrow by last/cwd/harness/has_errors and check span_count before reading full traces.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max traces"},
                "offset": {"type": "integer", "minimum": 0, "maximum": 10000, "description": "skip N traces for pagination"},
                "harness": {"type": "string", "description": "filter by harness: claude-code, codex, or antigravity"},
                "session_id": {"type": "string", "description": "filter by exact session id"},
                "device_id": {"type": "string", "description": "filter by capture device id"},
                "cwd": {"type": "string", "description": "case-insensitive substring filter on workspace directory"},
                "model": {"type": "string", "description": "case-insensitive substring filter on model name"},
                "has_errors": {"type": "boolean", "description": "true for sessions with failed tools, false for error-free sessions"},
                "min_turns": {"type": "integer", "minimum": 0, "maximum": 10000, "description": "minimum distinct turns"},
                "last": {"type": "string", "description": "relative time window such as 30m, 2h, 7d, 2w (overrides since)"},
                "since": {"type": "string", "description": "minimum start time: ISO-8601 date/timestamp, duration (7d), or Unix nanoseconds"},
                "until": {"type": "string", "description": "maximum start time: ISO-8601 date/timestamp, duration, or Unix nanoseconds"},
                "order": {"type": "string", "enum": ["start_desc", "start_asc", "last_activity", "last_activity_desc", "last_activity_asc"], "description": "sort order"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "sessions",
            "description": "Alias for list_traces; returns harness sessions/traces with cwd, models, duration, counts, and usage.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max sessions"},
                "offset": {"type": "integer", "minimum": 0, "maximum": 10000, "description": "skip N sessions for pagination"},
                "harness": {"type": "string", "description": "filter by harness: claude-code, codex, or antigravity"},
                "session_id": {"type": "string", "description": "filter by exact session id"},
                "device_id": {"type": "string", "description": "filter by capture device id"},
                "cwd": {"type": "string", "description": "case-insensitive substring filter on workspace directory"},
                "model": {"type": "string", "description": "case-insensitive substring filter on model name"},
                "has_errors": {"type": "boolean", "description": "true for sessions with failed tools, false for error-free sessions"},
                "min_turns": {"type": "integer", "minimum": 0, "maximum": 10000, "description": "minimum distinct turns"},
                "last": {"type": "string", "description": "relative time window such as 30m, 2h, 7d, 2w (overrides since)"},
                "since": {"type": "string", "description": "minimum start time: ISO-8601 date/timestamp, duration (7d), or Unix nanoseconds"},
                "until": {"type": "string", "description": "maximum start time: ISO-8601 date/timestamp, duration, or Unix nanoseconds"},
                "order": {"type": "string", "enum": ["start_desc", "start_asc", "last_activity", "last_activity_desc", "last_activity_asc"], "description": "sort order"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "session_overview",
            "description": "High-signal digest of one session in a single call: metadata, cwd, models, duration, token usage, top tools, subagents, errors, and per-turn summary (with prompt/reply previews when raw=1). Best for traces under ~1,000 spans; for larger traces prefer list_turns + trace_stats + list_errors or delegate synthesis to a lightweight subagent.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "trace id or unambiguous prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to include truncated prompt/response previews (reader must be enabled); default 0"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "get_waterfall",
            "description": "Render an ASCII execution waterfall tree with latencies and integrity summary for a trace or single turn.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "trace id or unambiguous prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "turn_id": {"type": "string", "description": "optional turn id to scope waterfall to one turn"},
                "ordinal": {"type": "integer", "minimum": -1000, "maximum": 1000, "description": "optional turn ordinal (1-based, or negative like -1 for latest turn)"}
            }}
        },
        {
            "name": "get_trace",
            "description": "Get all spans for a trace id or session id. Large sessions: avoid in the main context; use session_overview, list_turns + get_turn, get_trace_page, jq, or a lightweight subagent instead. Pass view=\"compact\" for decoded flat attrs/duration_ms/start_iso.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "trace id or unambiguous prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "view": {"type": "string", "enum": ["otlp", "compact"], "description": "otlp (default) or compact (flat attrs, start_iso, duration_ms, tool_category)"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to decrypt raw prompt/tool values (reader must be enabled); default 0"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "get_trace_page",
            "description": "One bounded page (1-100 rows) of a trace, oldest first. Returns {rows, next_cursor, complete}; pass next_cursor back until complete is true.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "trace id or unambiguous prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "cursor": {"type": "string", "description": "next_cursor from the previous page"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "rows per page (default 100)"},
                "view": {"type": "string", "enum": ["otlp", "compact"], "description": "otlp (default) or compact"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to decrypt raw values; default 0"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "list_turns",
            "description": "List the turns (user prompts) of one trace with span/tool/error counts and bounds, oldest first by default. Use get_turn with turn_id or ordinal to read one turn.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "trace id or unambiguous prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "last": {"type": "string", "description": "relative time window such as 30m, 2h, 7d (overrides since)"},
                "since": {"type": "string", "description": "minimum turn start: ISO-8601, duration, or Unix nanoseconds"},
                "until": {"type": "string", "description": "maximum turn start: ISO-8601, duration, or Unix nanoseconds"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max turns"},
                "order": {"type": "string", "enum": ["start_asc", "start_desc"], "description": "sort order"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "get_turn",
            "description": "Spans of one turn as a bounded page: {rows, next_cursor, complete}. Accepts turn_id or ordinal (1-based, or negative like -1 for latest turn) and trace_id or session_id.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "trace id or unambiguous prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "turn_id": {"type": "string", "description": "turn_id from list_turns (alternative to ordinal)"},
                "ordinal": {"type": "integer", "minimum": -1000, "maximum": 1000, "description": "turn ordinal: 1-based positive or negative from end (-1 = latest)"},
                "cursor": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100},
                "view": {"type": "string", "enum": ["otlp", "compact"], "description": "otlp (default) or compact"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to decrypt raw values; default 0"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "search_spans",
            "description": "Search spans across harnesses with exact, comma-separated, or * wildcard matching on tool_name/name, semantic tool_category, ISO-8601/relative time bounds, or public metadata keyword search via query (uses collector/D1 search_metadata or bounded live public metadata match without raw decryption, excluding hook:* plumbing); newest first by default.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "query": {"type": "string", "description": "search public span metadata (name, tool_name, cwd, model, error_type, mcp_server, agent_type) without raw decryption; cannot be combined with raw=1"},
                "trace_id": {"type": "string"},
                "turn_id": {"type": "string", "description": "exact turn id from list_turns"},
                "session_id": {"type": "string"},
                "harness": {"type": "string", "description": "filter by harness: claude-code, codex, or antigravity"},
                "cwd": {"type": "string", "description": "substring filter on workspace directory (sent to D1 in query mode, or applied client-side)"},
                "tool_name": {"type": "string", "description": "exact tool name, comma-separated list (Bash,run_command), or * wildcard (*edit*)"},
                "tool_category": {"type": "string", "description": "comma-separated categories: shell, file_read, file_write, search, subagent, web, mcp"},
                "name": {"type": "string", "description": "span name, comma-separated list, or * wildcard (turn:*)"},
                "status": {"type": "string", "description": "OTLP status 0/1/2 or unset/ok/error"},
                "kind": {"type": "string", "description": "OTLP span kind code"},
                "include_hooks": {"type": "boolean", "description": "include hook:* and plumbing spans when searching by query (default false)"},
                "last": {"type": "string", "description": "relative time window such as 30m, 2h, 7d (overrides since)"},
                "since": {"type": "string", "description": "start lower bound: ISO-8601, duration, or Unix nanoseconds"},
                "until": {"type": "string", "description": "start upper bound: ISO-8601, duration, or Unix nanoseconds"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max spans (1..=1000 without query; clamped to 1..=100 when query is set)"},
                "offset": {"type": "integer", "minimum": 0, "maximum": 10000, "description": "skip N spans for pagination"},
                "order": {"type": "string", "enum": ["start_desc", "start_asc"], "description": "sort order"},
                "view": {"type": "string", "enum": ["otlp", "compact"], "description": "otlp (default) or compact (flat attrs, start_iso, duration_ms, tool_category)"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to decrypt raw prompt/tool values (reader must be enabled); default 0"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "list_errors",
            "description": "Failure-first view of error spans (status=2) across sessions or within one trace, with decoded fields and truncated input/error previews when raw=1.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string"},
                "turn_id": {"type": "string"},
                "session_id": {"type": "string"},
                "harness": {"type": "string", "description": "claude-code, codex, or antigravity"},
                "tool_name": {"type": "string", "description": "exact, comma list, or * wildcard"},
                "tool_category": {"type": "string", "description": "shell, file_read, file_write, search, subagent, web, mcp"},
                "last": {"type": "string", "description": "relative time window such as 2h, 7d"},
                "since": {"type": "string"},
                "until": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "max errors (default 50)"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to include truncated tool input/error previews"},
                "jq": {"type": "string"}
            }}
        },
        {
            "name": "get_span_context",
            "description": "Inspect one span with its ancestor chain and neighboring spans before/after in compact decoded form.",
            "inputSchema": {"type": "object", "additionalProperties": false, "required": ["span_id"], "properties": {
                "trace_id": {"type": "string", "description": "trace id or prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "span_id": {"type": "string", "description": "target span_id"},
                "window": {"type": "integer", "minimum": 0, "maximum": 20, "description": "neighboring spans before and after (default 3)"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to decrypt raw values; default 0"},
                "jq": {"type": "string"}
            }}
        },
        {
            "name": "list_subagents",
            "description": "Summarize all subagents in one trace with agent_id, agent_type, status, duration, and span/tool/error counts.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "trace id or prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "jq": {"type": "string"}
            }}
        },
        {
            "name": "files_touched",
            "description": "Extract file paths read, written, or searched in a trace or turn by decrypting tool inputs locally (reader must be enabled).",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "trace id or prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "turn_id": {"type": "string", "description": "optional turn id"},
                "ordinal": {"type": "integer", "minimum": -1000, "maximum": 1000, "description": "optional turn ordinal (1-based or negative from end)"},
                "jq": {"type": "string"}
            }}
        },
        {
            "name": "search_content",
            "description": "Search decrypted prompts, replies, tool inputs/outputs, and errors locally in RAM (single batch prompt per call; collector and broker never see raw search terms or plaintext). Accepts query or queries=[...] (1-20 strings in one Touch ID batch). Supports exact literal/regex grep or conceptual mode='semantic' (local MTPLX 0.6B embeddings + GSV2 age-sealed shards + top-20 full-doc rerank confidence gate). For broad cross-session lookups, delegate exploration and synthesis to a lightweight subagent so snippets do not bloat the parent context.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "query": {"type": "string", "description": "keyword, phrase, regex pattern (when regex=true), or natural-language query (when mode='semantic'); mutually exclusive with queries"},
                "queries": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 20, "description": "1 to 20 queries executed against one local decryption batch; mutually exclusive with query"},
                "mode": {"type": "string", "enum": ["literal", "regex", "semantic"], "description": "search mode: literal (default), regex, or semantic (MTPLX 0.6B dense + rerank + GSV2 sealed shards)"},
                "regex": {"type": "boolean", "description": "treat query as a regular expression (literal/regex mode)"},
                "case_sensitive": {"type": "boolean", "description": "case-sensitive match (literal/regex mode, default false)"},
                "rerank": {"type": "boolean", "description": "enable top-20 full-doc cross-encoder confidence/abstention scoring in semantic mode (default true)"},
                "shards_only": {"type": "boolean", "description": "search only age-sealed vector shards in state.db without re-fetching live spans (semantic mode, default false)"},
                "index_new": {"type": "boolean", "description": "seal newly embedded live spans into vector shards in state.db (semantic mode, default false in MCP to keep tool calls read-only)"},
                "trace_id": {"type": "string"},
                "session_id": {"type": "string"},
                "harness": {"type": "string"},
                "cwd": {"type": "string", "description": "substring filter on workspace directory"},
                "tool_name": {"type": "string", "description": "exact, comma list, or * wildcard"},
                "tool_category": {"type": "string", "description": "shell, file_read, file_write, search, subagent, web, mcp"},
                "status": {"type": "string", "description": "OTLP status code 0/1/2"},
                "last": {"type": "string", "description": "relative time window such as 2h, 7d, 30d"},
                "since": {"type": "string"},
                "until": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "max matching snippets (default 20)"},
                "max_spans": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max candidate spans scanned in live mode (default 200)"},
                "jq": {"type": "string"}
            }}
        },
        {
            "name": "compare_turns",
            "description": "Compare two turns in one trace side-by-side: duration, span/tool/error counts, per-tool diffs, and token usage deltas.",
            "inputSchema": {"type": "object", "additionalProperties": false, "required": ["turn_a", "turn_b"], "properties": {
                "trace_id": {"type": "string", "description": "trace id or prefix (alternative to session_id)"},
                "session_id": {"type": "string", "description": "session id or prefix (alternative to trace_id)"},
                "turn_a": {"type": "string", "description": "first turn_id or ordinal (e.g. \"1\" or \"-2\")"},
                "turn_b": {"type": "string", "description": "second turn_id or ordinal (e.g. \"2\" or \"-1\")"},
                "jq": {"type": "string"}
            }}
        },
        {
            "name": "trace_stats",
            "description": "Per-tool rollups: span counts, error counts, average duration. Optionally scoped to one trace/session and/or turn.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "limit to one trace (or unambiguous prefix)"},
                "session_id": {"type": "string", "description": "limit to one session (alternative to trace_id)"},
                "turn_id": {"type": "string", "description": "limit to one turn (exact turn id)"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "token_usage",
            "description": "Where did the tokens go: API token usage rolled up by harness, model, session, turn, agent_type, agent, cwd, day or week, with uncached input, cache read, cache write (5m/1h), output and reasoning kept apart, prompt-size buckets and totals. Top 20 groups by default. estimated_usd, unpriced_calls and unpriced_tokens appear only when the owner configured usage-prices.json; estimated_usd is null for any group or total that includes a model with no configured price (never a partial figure), and order=cost sorts those last.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "group_by": {"type": "string", "description": "comma-separated, up to 4 of harness, model, session, turn, agent_type, agent, cwd, day, week (default model)"},
                "last_days": {"type": "integer", "minimum": 1, "maximum": 3660, "description": "only calls from the last N days (overrides since)"},
                "last": {"type": "string", "description": "relative time window such as 2h, 7d, 30d (overrides since)"},
                "since": {"type": "string", "description": "earliest call: ISO-8601, duration, or decimal Unix nanoseconds"},
                "until": {"type": "string", "description": "latest call: ISO-8601, duration, or decimal Unix nanoseconds"},
                "harness": {"type": "string", "description": "claude-code, codex, or antigravity"},
                "session_id": {"type": "string"},
                "trace_id": {"type": "string"},
                "turn_id": {"type": "string", "description": "exact turn id from list_turns"},
                "model": {"type": "string", "description": "exact model name"},
                "agent": {"type": "string", "enum": ["main", "subagent"], "description": "only the main agent's or only subagents' calls"},
                "cwd": {"type": "string", "description": "exact working directory"},
                "order": {"type": "string", "enum": ["tokens", "calls", "input", "cache_read", "cache_write", "output", "reasoning", "prompt_max", "over_200k", "key", "cost"], "description": "sort groups (descending; key sorts by the group columns; cost needs a price table)"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max groups (default 20)"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "response_fields",
            "description": "Describe top-level JSON response fields for gently MCP tools.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "tool": {"type": "string", "enum": [
                    "list_traces", "sessions", "session_overview", "get_waterfall",
                    "get_trace", "get_trace_page", "list_turns", "get_turn",
                    "search_spans", "list_errors", "get_span_context", "list_subagents",
                    "files_touched", "search_content", "compare_turns",
                    "trace_stats", "token_usage", "span_attr_keys"
                ]},
                "jq": {"type": "string", "description": "local jq filter applied to the schema result before returning"}
            }}
        },
        {
            "name": "span_attr_keys",
            "description": "Discover span/resource attribute keys across recent matching spans.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string"},
                "turn_id": {"type": "string", "description": "exact turn id from list_turns"},
                "session_id": {"type": "string"},
                "harness": {"type": "string", "description": "filter by harness: claude-code, codex, or antigravity"},
                "tool_name": {"type": "string", "description": "exact, comma list, or * wildcard"},
                "tool_category": {"type": "string", "description": "shell, file_read, file_write, search, subagent, web, mcp"},
                "name": {"type": "string", "description": "span name, comma list, or * wildcard"},
                "status": {"type": "string", "description": "OTLP status code 0/1/2"},
                "kind": {"type": "string", "description": "OTLP span kind code"},
                "last": {"type": "string", "description": "relative time window such as 2h, 7d"},
                "since": {"type": "string", "description": "start lower bound: ISO-8601, duration, or Unix nanoseconds"},
                "until": {"type": "string", "description": "start upper bound: ISO-8601, duration, or Unix nanoseconds"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max spans to inspect"},
                "offset": {"type": "integer", "minimum": 0, "maximum": 10000},
                "order": {"type": "string", "enum": ["start_desc", "start_asc"], "description": "sort order"},
                "jq": {"type": "string", "description": "local jq filter applied to the discovered keys before returning"}
            }}
        }
    ])
}

#[cfg(test)]
mod schema_tests {
    use super::*;
    #[test]
    fn shipped_schemas_use_supported_types_and_enforce_their_own_bounds() {
        for spec in tool_specs().as_array().unwrap() {
            for property in spec["inputSchema"]["properties"]
                .as_object()
                .unwrap()
                .values()
            {
                assert!(
                    matches!(
                        property["type"].as_str(),
                        Some("string" | "integer" | "boolean" | "array")
                    ),
                    "add explicit validation for new schema types"
                );
                if property["type"].as_str() == Some("array") {
                    assert!(
                        matches!(
                            property["items"]["type"].as_str(),
                            Some("string" | "integer" | "boolean")
                        ),
                        "array schema property must validate items type"
                    );
                }
            }
        }
        for (value, valid) in [
            (json!(1), true),
            (json!(5.0), true),
            (json!(1000), true),
            (json!(0), false),
            (json!(1001), false),
            (json!(1.5), false),
        ] {
            assert_eq!(
                validate_tool(&json!({"name":"search_spans","arguments":{"limit":value}})).is_ok(),
                valid
            );
        }
    }
    #[test]
    fn turn_tool_schemas_enforce_their_bounds() {
        let call = |name: &str, args: Value| validate_tool(&json!({"name":name,"arguments":args}));
        assert!(call("search_spans", json!({"raw": 2})).is_err());
        assert!(call("search_spans", json!({"raw": 1})).is_ok());
        assert!(call("get_trace_page", json!({"trace_id":"t","turn_id":"x"})).is_err());
        assert!(call(
            "get_turn",
            json!({"trace_id":"t","turn_id":"x","limit":101})
        )
        .is_err());
        assert!(call(
            "get_turn",
            json!({"trace_id":"t","turn_id":"x","limit":100})
        )
        .is_ok());
        assert!(call("list_turns", json!({"trace_id":"t","limit":1000})).is_ok());
    }
    #[test]
    fn raw_argument_defaults_to_metadata() {
        assert_eq!(raw_arg(&json!({})), RawMode::Metadata);
        assert_eq!(raw_arg(&json!({"raw": 0})), RawMode::Metadata);
        assert_eq!(raw_arg(&json!({"raw": 1})), RawMode::Resolve);
    }
    #[test]
    fn response_fields_cover_every_tool_except_response_fields_itself() {
        let all = response_fields(None).unwrap();
        let specs = tool_specs();
        let spec_names: Vec<&str> = specs
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .filter(|n| *n != "response_fields")
            .collect();
        let enum_values = specs
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "response_fields")
            .unwrap()["inputSchema"]["properties"]["tool"]["enum"]
            .clone();
        for name in spec_names {
            assert!(
                all.get(name).is_some(),
                "{name} missing from response_fields()"
            );
            assert!(
                enum_values.as_array().unwrap().contains(&json!(name)),
                "{name}"
            );
        }
    }
    #[test]
    fn integer_schema_uses_preserved_decimal_not_rounded_f64() {
        for (number, valid) in [
            ("1.00000000000000001", false),
            ("1000.00000000000000001", false),
            ("5.0", true),
            ("5e0", true),
            ("0.5e1", true),
            ("1e-100", false),
            ("0e-100", false),
        ] {
            let params = crate::json_fidelity::parse(&format!(
                r#"{{"name":"search_spans","arguments":{{"limit":{number}}}}}"#
            ))
            .unwrap();
            assert_eq!(validate_tool(&params).is_ok(), valid, "{number}");
        }
    }
    #[test]
    fn fixed_tool_failures_do_not_echo_error_chains() {
        use crate::query_client::QueryFailure;
        let private = "synthetic-private-error-canary";
        for error in [
            anyhow::anyhow!(private),
            anyhow::anyhow!(private).context(ToolFailure::Filter),
            anyhow::anyhow!(private).context(ToolFailure::ResultTooLarge(1)),
            anyhow::anyhow!(private).context(QueryFailure::RawBudget),
            anyhow::anyhow!(private).context(QueryFailure::ReaderUnavailable),
            anyhow::anyhow!(private).context(QueryFailure::RawDecrypt),
            anyhow::anyhow!(private).context(QueryFailure::WatcherUnavailable),
            anyhow::anyhow!(private).context(QueryFailure::WatcherRelayed),
            anyhow::anyhow!(private).context(QueryFailure::TraceRawBudget),
            anyhow::anyhow!(private).context(QueryFailure::TraceTooLarge),
            anyhow::anyhow!(private).context(QueryFailure::TraceUnstable),
            anyhow::anyhow!(private).context(QueryFailure::RawNotEnabled),
            anyhow::anyhow!(private).context(QueryFailure::TurnsUnsupported),
        ] {
            assert!(!tool_failure(&error).contains(private));
        }
    }
    #[test]
    fn reader_failures_name_the_reader_not_the_collector() {
        use crate::query_client::QueryFailure;
        for reason in [
            "secure enclave reader timed out",
            "secure enclave reader failed",
            "no matching reader identity",
        ] {
            let error = anyhow::Error::new(gently_raw::Error::Crypto(reason))
                .context(QueryFailure::RawDecrypt);
            let text = tool_failure(&error);
            assert_eq!(text, QueryFailure::RawDecrypt.to_string());
            assert_ne!(text, COLLECTOR_FAILURE);
            assert!(!text.contains(reason));
        }
    }
    #[test]
    fn argument_errors_name_schema_keys_and_only_present_bounds() {
        let schema = json!({"required": ["trace_id"], "properties": {
            "trace_id": {"type": "string"},
            "any": {"type": "integer"},
            "floor": {"type": "integer", "minimum": 1},
            "ceiling": {"type": "integer", "maximum": 9}
        }});
        let message = |args: Value| {
            validate_arguments(&schema, args.as_object().unwrap())
                .unwrap_err()
                .1
        };
        assert_eq!(
            message(json!({})),
            "Missing required tool argument: trace_id"
        );
        for (args, text) in [
            (json!({"any": 1.5}), "Invalid any: expected integer"),
            (
                json!({"floor": 0}),
                "Invalid floor: expected integer of at least 1",
            ),
            (
                json!({"ceiling": 10}),
                "Invalid ceiling: expected integer of at most 9",
            ),
        ] {
            let mut args = args;
            args["trace_id"] = json!("t");
            assert_eq!(message(args), text);
        }
        assert_eq!(
            message(json!({"trace_id": "t", "caller-chosen-key": 1})),
            "Unknown tool argument"
        );
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    fn dispatch(method: &str, _: &Value) -> std::result::Result<Value, RpcError> {
        Ok(json!({ "handled": method }))
    }
    fn request(method: &str) -> Incoming {
        Incoming::Request {
            id: json!(7),
            method: method.into(),
            params: json!({}),
        }
    }
    #[test]
    fn lifecycle_rules_are_one_transition_each() {
        use Lifecycle::*;
        let initialized = || Incoming::Notification("notifications/initialized".into());
        let code = |reply: Option<Value>| reply.unwrap()["error"]["code"].clone();
        let handled = |reply: Option<Value>| reply.unwrap()["result"]["handled"].clone();

        let (state, reply) = step(AwaitingInitialize, request("ping"), dispatch);
        assert_eq!((state, handled(reply)), (AwaitingInitialize, json!("ping")));
        let (state, reply) = step(AwaitingInitialize, request("tools/list"), dispatch);
        assert_eq!((state, code(reply)), (AwaitingInitialize, json!(-32600)));
        assert_eq!(
            step(AwaitingInitialize, initialized(), dispatch),
            (AwaitingInitialize, None)
        );
        let (state, reply) = step(AwaitingInitialize, request("initialize"), |_, _| {
            Err(rpc_failure(-32602, "Missing initialization fields"))
        });
        assert_eq!((state, code(reply)), (AwaitingInitialize, json!(-32602)));
        let (state, reply) = step(AwaitingInitialize, request("initialize"), dispatch);
        assert_eq!(
            (state, handled(reply)),
            (AwaitingInitialized, json!("initialize"))
        );

        let (state, reply) = step(AwaitingInitialized, request("tools/list"), dispatch);
        assert_eq!((state, code(reply)), (AwaitingInitialized, json!(-32600)));
        assert_eq!(
            step(AwaitingInitialized, initialized(), dispatch),
            (Ready, None)
        );

        for state in [AwaitingInitialized, Ready] {
            let (next, reply) = step(state, request("initialize"), dispatch);
            assert_eq!(next, state);
            assert_eq!(reply.unwrap()["error"]["message"], "Already initialized");
        }
        let (state, reply) = step(Ready, request("tools/list"), dispatch);
        assert_eq!((state, handled(reply)), (Ready, json!("tools/list")));
        assert_eq!(step(Ready, initialized(), dispatch), (Ready, None));
        for state in [AwaitingInitialize, AwaitingInitialized, Ready] {
            assert_eq!(step(state, Incoming::Response, dispatch), (state, None));
            assert_eq!(step(state, Incoming::Blank, dispatch), (state, None));
        }
    }
    #[test]
    fn client_responses_decode_as_responses_and_malformed_envelopes_as_invalid() {
        for message in [
            r#"{"jsonrpc":"2.0","id":4,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"x"}}"#,
        ] {
            assert_eq!(decode(message.as_bytes()), Incoming::Response, "{message}");
        }
        for (message, id) in [
            (r#"{"jsonrpc":"1.0","id":4,"result":{}}"#, json!(4)),
            (r#"{"jsonrpc":"2.0","id":42,"method":false}"#, json!(42)),
            (r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#, Value::Null),
            ("[]", Value::Null),
        ] {
            assert_eq!(
                decode(message.as_bytes()),
                Incoming::Invalid(id),
                "{message}"
            );
        }
        assert_eq!(decode(b""), Incoming::Unparseable);
        assert_eq!(decode(b" \r\n"), Incoming::Blank);
    }
}

#[cfg(test)]
mod result_tests {
    use super::*;

    #[test]
    fn tool_results_over_the_text_limit_are_refused_with_a_way_forward() {
        let small = json!([{"name": "synthetic"}]);
        assert!(bounded_text(&small).is_ok());
        let large = json!(["x".repeat(MAX_TOOL_RESULT_BYTES)]);
        let error = bounded_text(&large).unwrap_err();
        let text = tool_failure(&error);
        assert_ne!(text, COLLECTOR_FAILURE);
        assert!(text.contains("over the 8388608-byte limit"));
        assert!(text.contains("select fields with jq"));
    }

    #[test]
    fn trace_assembly_limits_reach_the_client_by_name() {
        use crate::query_client::QueryFailure;
        for failure in [
            QueryFailure::TraceRawBudget,
            QueryFailure::TraceTooLarge,
            QueryFailure::TraceUnstable,
            QueryFailure::RawNotEnabled,
            QueryFailure::TurnsUnsupported,
        ] {
            let text = tool_failure(&failure.into());
            assert_eq!(text, failure.to_string());
            assert_ne!(text, COLLECTOR_FAILURE);
        }
    }

    #[test]
    fn semantic_failures_reach_the_client_by_name() {
        use crate::semantic_client::SemanticFailure;
        for failure in [
            SemanticFailure::WorkerUnavailable,
            SemanticFailure::ModelNotCached,
            SemanticFailure::InvalidModeCombination("semantic mode combination error"),
            SemanticFailure::LocalReaderRequired,
        ] {
            let text = tool_failure(&failure.into());
            assert_ne!(text, COLLECTOR_FAILURE);
        }
    }
}
