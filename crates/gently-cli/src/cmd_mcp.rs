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
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, Write};

const MAX_FRAME_BYTES: usize = 1024 * 1024;

const PROTOCOL_VERSION: &str = "2025-06-18";

pub fn run() -> Result<()> {
    let cfg = Config::load()?;
    let client = QueryClient::new(&cfg)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let tools = Tools {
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
    if let Some(error) = error.downcast_ref::<crate::query_client::QueryFailure>() {
        return error.to_string();
    }
    if let Some(error) = error.downcast_ref::<crate::usage_report::UsageFailure>() {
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
    client: &'a QueryClient,
    runtime: &'a tokio::runtime::Runtime,
    state_dir: &'a std::path::Path,
    /// Whether this device reads Claude transcripts for usage.
    capture_usage: bool,
}

fn serve(mut input: impl BufRead, output: &mut impl Write, tools: &Tools) -> Result<()> {
    let mut lifecycle = Lifecycle::AwaitingInitialize;
    while let Some(bytes) = frame(&mut input)? {
        let reply;
        (lifecycle, reply) = step(lifecycle, decode(&bytes), |method, params| {
            handle(method, params, tools)
        });
        if let Some(reply) = reply {
            writeln!(output, "{reply}")?;
            output.flush()?;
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
    validate_arguments(&spec["inputSchema"], args)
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
        let valid = match property["type"].as_str() {
            Some("string") => value.as_str().is_some(),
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
        _ if property.get("enum").is_some() => format!("one of {}", property["enum"]),
        _ => "string".into(),
    }
}

fn call_tool(params: &Value, tools: &Tools) -> Result<Value> {
    let (client, rt) = (tools.client, tools.runtime);
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    let jq = str_arg(&args, "jq");
    let payload: Value = match name {
        "list_traces" | "sessions" => {
            let f = TraceFilters {
                limit: limit_arg(&args),
                harness: str_arg(&args, "harness"),
                session_id: str_arg(&args, "session_id"),
                since: str_arg(&args, "since"),
                until: str_arg(&args, "until"),
                order: str_arg(&args, "order"),
            };
            serde_json::to_value(rt.block_on(client.traces(&f))?)?
        }
        "get_trace" => {
            serde_json::to_value(rt.block_on(client.trace(&trace_id_arg(&args), raw_arg(&args)))?)?
        }
        "get_trace_page" | "get_turn" => {
            let page = rt.block_on(client.trace_page(
                &trace_id_arg(&args),
                str_arg(&args, "turn_id").as_deref(),
                str_arg(&args, "cursor").as_deref(),
                limit_arg(&args),
                raw_arg(&args),
            ))?;
            serde_json::to_value(page)?
        }
        "list_turns" => {
            let f = TurnFilters {
                since: str_arg(&args, "since"),
                until: str_arg(&args, "until"),
                limit: limit_arg(&args),
                order: str_arg(&args, "order"),
            };
            serde_json::to_value(rt.block_on(client.turns(&trace_id_arg(&args), &f))?)?
        }
        "search_spans" => {
            serde_json::to_value(rt.block_on(client.spans(&span_filters(&args), raw_arg(&args)))?)?
        }
        "trace_stats" => {
            let f = StatsFilters {
                trace_id: str_arg(&args, "trace_id"),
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
        "response_fields" => response_fields(str_arg(&args, "tool").as_deref())?,
        "span_attr_keys" => {
            let rows = rt.block_on(client.spans(&span_filters(&args), RawMode::Metadata))?;
            span_attr_keys(&rows)
        }
        other => anyhow::bail!("unknown tool: {other}"),
    };
    let payload = mcp_jq::apply(payload, jq.as_deref()).context(ToolFailure::Filter)?;

    // MCP tool results return content blocks; embed the JSON as text.
    Ok(json!({
        "isError": false,
        "content": [{"type": "text", "text": bounded_text(&payload)?}]
    }))
}

/// One tool result is at most this many bytes of text. `get_trace` can
/// assemble far more (up to 32 MiB of rows) than a client can use in context.
const MAX_TOOL_RESULT_BYTES: usize = 8 * 1024 * 1024;

fn bounded_text(payload: &Value) -> Result<String> {
    let text = serde_json::to_string_pretty(payload)?;
    anyhow::ensure!(
        text.len() <= MAX_TOOL_RESULT_BYTES,
        ToolFailure::ResultTooLarge(text.len())
    );
    Ok(text)
}

fn str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

fn trace_id_arg(args: &Value) -> String {
    str_arg(args, "trace_id").unwrap_or_default()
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
    args.get("limit").and_then(Value::as_f64).map(|v| v as u32)
}

/// Groups an agent can hold in context; jq or a larger limit asks for more.
const DEFAULT_USAGE_GROUPS: u32 = 20;

fn usage_filters(args: &Value) -> Result<crate::usage_report::UsageFilters> {
    let since = match args.get("last_days").and_then(Value::as_u64) {
        Some(days) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos();
            Some(crate::usage_report::since_last(&format!("{days}d"), now)?)
        }
        None => str_arg(args, "since"),
    };
    Ok(crate::usage_report::UsageFilters {
        group_by: str_arg(args, "group_by")
            .map(|by| by.split(',').map(|d| d.trim().to_string()).collect())
            .unwrap_or_else(|| vec!["model".into()]),
        since,
        until: str_arg(args, "until"),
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

fn span_filters(args: &Value) -> SpanFilters {
    SpanFilters {
        trace_id: str_arg(args, "trace_id"),
        turn_id: str_arg(args, "turn_id"),
        session_id: str_arg(args, "session_id"),
        harness: str_arg(args, "harness"),
        tool_name: str_arg(args, "tool_name"),
        name: str_arg(args, "name"),
        status: str_arg(args, "status"),
        kind: str_arg(args, "kind"),
        since: str_arg(args, "since"),
        until: str_arg(args, "until"),
        limit: limit_arg(args),
        order: str_arg(args, "order"),
    }
}

const USAGE_SUMMARY_NOTE: &str = "usage is null when no API usage was recorded, else {calls, input_tokens (uncached), cache_read_tokens, cache_write_tokens, output_tokens (includes reasoning_tokens), reasoning_tokens, prompt_tokens_max}";

fn response_fields(tool: Option<&str>) -> Result<Value> {
    let all = json!({
        "list_traces": {
            "fields": ["trace_id", "session_id", "harness", "start", "last_activity", "span_count", "error_count", "turn_count", "usage"],
            "notes": [USAGE_SUMMARY_NOTE],
            "jq_examples": [
                "map({session_id, harness, last_activity})",
                ".[] | {trace_id, last_activity}",
                "map(select(.usage) | {session_id, cache_read: .usage.cache_read_tokens})"
            ]
        },
        "sessions": {
            "fields": ["trace_id", "session_id", "harness", "start", "last_activity", "span_count", "error_count", "turn_count", "usage"],
            "notes": [USAGE_SUMMARY_NOTE],
            "jq_examples": [
                "map({session_id, harness, last_activity})",
                ".[] | {trace_id, last_activity}",
                "map(select(.usage) | {session_id, cache_read: .usage.cache_read_tokens})"
            ]
        },
        "get_trace": {
            "fields": ["span_id", "trace_id", "parent_span_id", "name", "kind", "start_unix_nano", "end_unix_nano", "status", "session_id", "harness", "tool_name", "tool_use_id", "turn_id", "resource_json", "attrs_json", "effective_start_unix_nano", "effective_end_unix_nano"],
            "notes": ["attrs_json and resource_json are JSON-encoded OTLP key/value arrays"],
            "jq_examples": [
                "map({name, tool_name, status})",
                "map(select(.tool_name == \"Bash\") | {name, start_unix_nano})"
            ]
        },
        "search_spans": {
            "fields": ["span_id", "trace_id", "parent_span_id", "name", "kind", "start_unix_nano", "end_unix_nano", "status", "session_id", "harness", "tool_name", "tool_use_id", "turn_id", "resource_json", "attrs_json", "effective_start_unix_nano", "effective_end_unix_nano"],
            "notes": ["attrs_json and resource_json are JSON-encoded OTLP key/value arrays"],
            "jq_examples": [
                "map({name, tool_name, status})",
                "map(select(.tool_name == \"Bash\") | {name, start_unix_nano})"
            ]
        },
        "get_trace_page": {
            "fields": ["rows", "next_cursor", "complete"],
            "notes": ["rows have the get_trace fields; pass next_cursor back until complete is true"],
            "jq_examples": [
                ".rows | map({name, tool_name, status})",
                "{next_cursor, complete}"
            ]
        },
        "get_turn": {
            "fields": ["rows", "next_cursor", "complete"],
            "notes": ["rows have the get_trace fields; most turns fit in one page"],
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
            "description": "List harness sessions/traces, newest first by default.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max traces"},
                "harness": {"type": "string", "description": "filter by harness: claude-code, codex, or antigravity"},
                "session_id": {"type": "string", "description": "filter by exact session id"},
                "since": {"type": "string", "description": "minimum start_unix_nano"},
                "until": {"type": "string", "description": "maximum start_unix_nano"},
                "order": {"type": "string", "enum": ["start_desc", "start_asc", "last_activity", "last_activity_desc", "last_activity_asc"], "description": "sort order"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "sessions",
            "description": "Alias for list_traces; returns harness sessions/traces.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max sessions"},
                "harness": {"type": "string", "description": "filter by harness: claude-code, codex, or antigravity"},
                "session_id": {"type": "string", "description": "filter by exact session id"},
                "since": {"type": "string", "description": "minimum start_unix_nano"},
                "until": {"type": "string", "description": "maximum start_unix_nano"},
                "order": {"type": "string", "enum": ["start_desc", "start_asc", "last_activity", "last_activity_desc", "last_activity_asc"], "description": "sort order"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "get_trace",
            "description": "Get all spans for a trace id (for tree reconstruction). Large sessions: use list_turns then get_turn instead. raw=1 decrypts raw values when this reader is enabled for them (default metadata only). Results over 8 MiB of text are refused; use jq to select fields.",
            "inputSchema": {"type": "object", "additionalProperties": false, "required": ["trace_id"], "properties": {
                "trace_id": {"type": "string"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to decrypt raw prompt/tool values (reader must be enabled); default 0"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "get_trace_page",
            "description": "One bounded page (1-100 rows) of a trace, oldest first. Returns {rows, next_cursor, complete}; pass next_cursor back until complete is true. A 'trace changed' error means restart without a cursor.",
            "inputSchema": {"type": "object", "additionalProperties": false, "required": ["trace_id"], "properties": {
                "trace_id": {"type": "string"},
                "cursor": {"type": "string", "description": "next_cursor from the previous page"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "rows per page (default 100)"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to decrypt raw values; default 0"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "list_turns",
            "description": "List the turns (user prompts) of one trace with span/tool/error counts and bounds, oldest first by default. Use get_turn with a turn_id to read one turn.",
            "inputSchema": {"type": "object", "additionalProperties": false, "required": ["trace_id"], "properties": {
                "trace_id": {"type": "string"},
                "since": {"type": "string", "description": "minimum turn start_unix_nano (decimal nanoseconds)"},
                "until": {"type": "string", "description": "maximum turn start_unix_nano (decimal nanoseconds)"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max turns"},
                "order": {"type": "string", "enum": ["start_asc", "start_desc"], "description": "sort order"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "get_turn",
            "description": "Spans of one turn (its turn span, tools, marks, subagents and hook receipts) as a bounded page: {rows, next_cursor, complete}. Most turns fit in one page; pass next_cursor back while complete is false.",
            "inputSchema": {"type": "object", "additionalProperties": false, "required": ["trace_id", "turn_id"], "properties": {
                "trace_id": {"type": "string"},
                "turn_id": {"type": "string", "description": "turn_id from list_turns (the harness prompt/turn id)"},
                "cursor": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to decrypt raw values; default 0"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "search_spans",
            "description": "Search spans by indexed columns; newest first by default.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string"},
                "turn_id": {"type": "string", "description": "exact turn id from list_turns"},
                "session_id": {"type": "string"},
                "harness": {"type": "string", "description": "filter by harness: claude-code, codex, or antigravity"},
                "tool_name": {"type": "string"},
                "name": {"type": "string", "description": "span name"},
                "status": {"type": "string", "description": "OTLP status code 0/1/2"},
                "kind": {"type": "string", "description": "OTLP span kind code"},
                "since": {"type": "string", "description": "start_unix_nano lower bound"},
                "until": {"type": "string", "description": "start_unix_nano upper bound"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000},
                "order": {"type": "string", "enum": ["start_desc", "start_asc"], "description": "sort order"},
                "raw": {"type": "integer", "minimum": 0, "maximum": 1, "description": "1 to decrypt raw prompt/tool values (reader must be enabled); default 0"},
                "jq": {"type": "string", "description": "local jq filter applied to this tool's JSON result before returning"}
            }}
        },
        {
            "name": "trace_stats",
            "description": "Per-tool rollups: span counts, error counts, average duration. Optionally scoped to one trace and/or turn.",
            "inputSchema": {"type": "object", "additionalProperties": false, "properties": {
                "trace_id": {"type": "string", "description": "limit to one trace"},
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
                "since": {"type": "string", "description": "earliest call, decimal Unix nanoseconds"},
                "until": {"type": "string", "description": "latest call, decimal Unix nanoseconds"},
                "harness": {"type": "string", "description": "claude-code or codex"},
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
                "tool": {"type": "string", "enum": ["list_traces", "sessions", "get_trace", "get_trace_page", "list_turns", "get_turn", "search_spans", "trace_stats", "token_usage", "span_attr_keys"]},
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
                "tool_name": {"type": "string"},
                "name": {"type": "string", "description": "span name"},
                "status": {"type": "string", "description": "OTLP status code 0/1/2"},
                "kind": {"type": "string", "description": "OTLP span kind code"},
                "since": {"type": "string", "description": "start_unix_nano lower bound"},
                "until": {"type": "string", "description": "start_unix_nano upper bound"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "max spans to inspect"},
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
                    matches!(property["type"].as_str(), Some("string" | "integer")),
                    "add explicit validation for new schema types"
                );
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
}
