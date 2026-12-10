//! Integration test for the MCP stdio handshake: initialize + tools/list work
//! without touching the network (a collector URL is configured but unused).

use assert_cmd::Command;

#[test]
fn mcp_initialize_and_tools_list() {
    let dir = tempfile::tempdir().unwrap();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"synthetic-client","version":"1"},"_meta":{"$serde_json::private::Number":"ordinary metadata"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        "\n",
    );

    let assert = Command::cargo_bin("gently")
        .unwrap()
        .arg("mcp")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:9")
        .env("GENTLY_TOKEN", "t")
        .write_stdin(input)
        .assert()
        .success();

    let out = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 2, "one response per request");

    let init: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], "gently");
    // The server documents its own workflows, so no standalone skill is needed.
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(!instructions.is_empty() && instructions.len() < 8192);
    for marker in [
        "raw=0",
        "view=\"compact\"",
        "subagent",
        "list_traces",
        "session_overview",
        "list_errors",
        "search_content",
        "get_span_context",
        "files_touched",
        "token_usage",
        "compare_turns",
    ] {
        assert!(instructions.contains(marker), "instructions lack {marker}");
    }

    let tools: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"list_traces"));
    assert!(names.contains(&"sessions"));
    assert!(names.contains(&"get_trace"));
    assert!(names.contains(&"search_spans"));
    assert!(names.contains(&"trace_stats"));
    assert!(names.contains(&"response_fields"));
    assert!(names.contains(&"span_attr_keys"));
    for name in [
        "get_trace_page",
        "list_turns",
        "get_turn",
        "token_usage",
        "session_overview",
        "get_waterfall",
        "list_errors",
        "get_span_context",
        "list_subagents",
        "files_touched",
        "search_content",
        "compare_turns",
    ] {
        assert!(names.contains(&name), "{name}");
    }
    let tool = |name: &str| {
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()
            .clone()
    };
    let get_turn_props = &tool("get_turn")["inputSchema"]["properties"];
    for key in ["trace_id", "session_id", "turn_id", "ordinal", "view"] {
        assert!(get_turn_props.get(key).is_some(), "get_turn lacks {key}");
    }
    let usage = &tool("token_usage")["inputSchema"]["properties"];
    for key in [
        "group_by",
        "last_days",
        "since",
        "harness",
        "session_id",
        "agent",
        "order",
        "limit",
        "jq",
    ] {
        assert!(usage.get(key).is_some(), "{key}");
    }
    assert_eq!(
        usage["agent"]["enum"],
        serde_json::json!(["main", "subagent"])
    );
    // A partial cost must not read as a complete one: the tool says so where a
    // client looks (its description) and in response_fields.
    let description = tool("token_usage")["description"]
        .as_str()
        .unwrap()
        .to_owned();
    for word in ["null", "unpriced_calls", "unpriced_tokens"] {
        assert!(
            description.contains(word),
            "token_usage description lacks {word}"
        );
    }
    let search = &tool("search_spans")["inputSchema"]["properties"];
    assert!(search.get("turn_id").is_some() && search.get("raw").is_some());

    let sessions = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "sessions")
        .unwrap();
    let order_enum = sessions["inputSchema"]["properties"]["order"]["enum"]
        .as_array()
        .unwrap();
    assert!(order_enum.iter().any(|v| v == "last_activity"));
    assert!(sessions["inputSchema"]["properties"].get("jq").is_some());
}

#[test]
fn mcp_response_fields_accepts_jq_filter() {
    let dir = tempfile::tempdir().unwrap();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"synthetic-client","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"response_fields","arguments":{"tool":"sessions","jq":".fields"}}}"#,
        "\n",
    );

    let assert = Command::cargo_bin("gently")
        .unwrap()
        .arg("mcp")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:9")
        .env("GENTLY_TOKEN", "t")
        .write_stdin(input)
        .assert()
        .success();

    let out = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 2, "one response per request");

    let response: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    let fields: Vec<String> = serde_json::from_str(text).unwrap();
    assert!(fields.iter().any(|f| f == "last_activity"));
}

#[test]
fn mcp_metadata_handshake_does_not_unlock_or_require_an_opted_in_reader() {
    let dir = tempfile::tempdir().unwrap();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"synthetic-client","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"response_fields","arguments":{}}}"#,
        "\n",
    );
    let assert = Command::cargo_bin("gently")
        .unwrap()
        .arg("mcp")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "synthetic-reader")
        .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:9")
        .env("GENTLY_TOKEN", "synthetic-auth")
        .env("GENTLY_RESOLVE_RAW_VALUES", "1")
        .env("GENTLY_RAW_IDENTITY", dir.path().join("missing-reader.age"))
        .write_stdin(input)
        .assert()
        .success();
    let output = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let messages: Vec<serde_json::Value> = output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[2]["result"]["isError"], false);
    assert!(messages
        .iter()
        .all(|message| message.get("error").is_none()));
    assert!(assert.get_output().stderr.is_empty());
}

fn run_messages(input: String) -> Vec<serde_json::Value> {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("gently")
        .unwrap()
        .arg("mcp")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:9")
        .env("GENTLY_TOKEN", "synthetic-token")
        .write_stdin(input)
        .assert()
        .success();
    assert!(output.get_output().stderr.is_empty());
    String::from_utf8(output.get_output().stdout.clone())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn handshake() -> String {
    concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1900-01-01","capabilities":{},"clientInfo":{"name":"synthetic","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
    ).into()
}

#[test]
fn negotiation_ping_protocol_errors_and_tool_execution_errors() {
    let mut input = handshake();
    for (id, method, params) in [
        (2, "ping", serde_json::json!({})),
        (3, "unknown", serde_json::json!({})),
        (4, "tools/call", serde_json::json!({"name":"unknown"})),
        (5, "tools/call", serde_json::json!({"name":"get_trace"})),
        (
            6,
            "tools/call",
            serde_json::json!({"name":"search_spans","arguments":{"limit":4294967297u64}}),
        ),
        (
            7,
            "tools/call",
            serde_json::json!({"name":"search_spans","arguments":{"order":"invalid"}}),
        ),
        (
            8,
            "tools/call",
            serde_json::json!({"name":"trace_stats","arguments":{"jq":42}}),
        ),
        (
            11,
            "tools/call",
            serde_json::json!({"name":"get_turn","arguments":{"trace_id":"t"}}),
        ),
        (9, "tools/call", serde_json::json!({"name":"trace_stats"})),
        (
            10,
            "tools/call",
            serde_json::json!({"name":"response_fields","arguments":{"jq":"["}}),
        ),
        (
            12,
            "tools/call",
            serde_json::json!({"name":"get_trace","arguments":{"trace_id":"t","raw":1}}),
        ),
    ] {
        input += &format!(
            "{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        );
    }
    let rows = run_messages(input);
    assert_eq!(rows[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(rows[1]["result"], serde_json::json!({}));
    assert_eq!(rows[2]["error"]["code"], -32601);
    for row in &rows[3..9] {
        assert_eq!(row["error"]["code"], -32602);
    }
    assert!(rows[10]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("jq filter"));
    assert!(rows[11]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("not enabled for raw resolution"));
    for row in &rows[9..] {
        assert_eq!(row["result"]["isError"], true);
        assert!(row.get("error").is_none());
        assert!(!row.to_string().contains("synthetic-token"));
    }
}

#[test]
fn invalid_and_oversized_frames_recover_without_replying_to_notifications() {
    let mut input = String::from("invalid JSON\n[]\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n");
    input += &"x".repeat(1024 * 1024 + 1);
    input += "\n";
    input += &handshake();
    let rows = run_messages(input);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["error"]["code"], -32700);
    assert_eq!(rows[1]["error"]["code"], -32600);
    assert_eq!(rows[2]["error"]["code"], -32700);
    assert_eq!(rows[3]["result"]["serverInfo"]["name"], "gently");
}

#[test]
fn schema_valid_empty_jq_is_a_noop() {
    let input = handshake() + "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"response_fields\",\"arguments\":{\"tool\":\"sessions\",\"jq\":\"\"}}}\n";
    let rows = run_messages(input);
    assert_eq!(rows[1]["result"]["isError"], false);
}

#[test]
fn invalid_envelopes_preserve_detected_integer_or_string_ids() {
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":42,"method":false}"#,
        "\n",
        r#"{"jsonrpc":"wrong","id":"correlate","method":"ping"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
        "\n",
    );
    let rows = run_messages(input.into());
    assert_eq!(rows[0]["id"], 42);
    assert_eq!(rows[1]["id"], "correlate");
    assert!(rows[2]["id"].is_null());
    assert!(rows.iter().all(|row| row["error"]["code"] == -32600));
}

#[test]
fn lifecycle_gates_tools_until_initialized_and_allows_early_ping() {
    let init = handshake().lines().next().unwrap().to_owned();
    let input = format!("{{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"ping\"}}\n{{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"tools/list\"}}\n{init}\n{{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"tools/list\"}}\n{init}\n{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}\n{{\"jsonrpc\":\"2.0\",\"id\":13,\"method\":\"tools/list\"}}\n");
    let rows = run_messages(input);
    assert_eq!(
        rows.len(),
        6,
        "one reply per request, none for the notification"
    );
    assert_eq!(rows[0]["result"], serde_json::json!({}));
    assert_eq!(rows[1]["error"]["code"], -32600);
    assert_eq!(rows[3]["error"]["code"], -32600);
    assert_eq!(rows[4]["error"]["message"], "Already initialized");
    assert!(rows[5]["result"]["tools"].is_array());
}

#[test]
fn client_responses_are_ignored_without_a_reply() {
    let responses = concat!(
        r#"{"jsonrpc":"2.0","id":4,"result":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":5,"error":{"code":-32603,"message":"synthetic"}}"#,
        "\n",
    );
    let input = format!(
        "{responses}{}{responses}{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}}\n",
        handshake()
    );
    let rows = run_messages(input);
    assert_eq!(rows.len(), 2, "replies only to initialize and ping");
    assert_eq!(rows[0]["result"]["serverInfo"]["name"], "gently");
    assert_eq!(rows[1]["id"], 2);
    assert_eq!(rows[1]["result"], serde_json::json!({}));
}

#[test]
fn mcp_response_fields_describes_unpriced_usage() {
    let dir = tempfile::tempdir().unwrap();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"synthetic-client","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"response_fields","arguments":{"tool":"token_usage","jq":".notes"}}}"#,
        "\n",
    );

    let assert = Command::cargo_bin("gently")
        .unwrap()
        .arg("mcp")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:9")
        .env("GENTLY_TOKEN", "t")
        .write_stdin(input)
        .assert()
        .success();

    let out = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    let response: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    for word in ["unpriced_calls", "unpriced_tokens", "estimated_usd"] {
        assert!(
            text.contains(word),
            "response_fields notes lack {word}: {text}"
        );
    }
}

#[test]
fn mcp_exploration_tools_end_to_end() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let trace_id = "11111111111111111111111111111111";
    let turns_json = serde_json::json!([
        {
            "turn_id": "turn-1", "turn_span_id": "sp-t1", "name": "turn:1", "parent_span_id": null,
            "ordinal": 1, "start": "1700000100000000000", "end": "1700000105000000000",
            "span_count": 3, "tool_count": 1, "error_count": 1, "prompt_bytes": 42, "usage": null
        },
        {
            "turn_id": "turn-2", "turn_span_id": "sp-t2", "name": "turn:2", "parent_span_id": null,
            "ordinal": 2, "start": "1700000110000000000", "end": "1700000112000000000",
            "span_count": 1, "tool_count": 0, "error_count": 0, "prompt_bytes": 18, "usage": null
        }
    ]);
    let spans_json = serde_json::json!([
        {
            "span_id": "sp-t1", "trace_id": trace_id, "parent_span_id": null,
            "name": "turn:1", "kind": 0, "start_unix_nano": "1700000100000000000",
            "end_unix_nano": "1700000105000000000", "status": 0, "session_id": "sess-e2e",
            "harness": "antigravity", "tool_name": null, "tool_use_id": null, "turn_id": "turn-1",
            "resource_json": r#"[{"key":"gently.cwd","value":{"stringValue":"/repo/gently"}}]"#,
            "attrs_json": r#"[{"key":"gently.model","value":{"stringValue":"gemini-3-pro"}}]"#
        },
        {
            "span_id": "sp-err", "trace_id": trace_id, "parent_span_id": "sp-t1",
            "name": "tool:run_command", "kind": 1, "start_unix_nano": "1700000101000000000",
            "end_unix_nano": "1700000102000000000", "status": 2, "session_id": "sess-e2e",
            "harness": "antigravity", "tool_name": "run_command", "tool_use_id": "tu-1", "turn_id": "turn-1",
            "resource_json": r#"[{"key":"gently.cwd","value":{"stringValue":"/repo/gently"}}]"#,
            "attrs_json": r#"[{"key":"gently.event","value":{"stringValue":"PostToolUseFailure"}}]"#
        },
        {
            "span_id": "sp-ag", "trace_id": trace_id, "parent_span_id": "sp-t1",
            "name": "agent:research", "kind": 1, "start_unix_nano": "1700000103000000000",
            "end_unix_nano": "1700000104000000000", "status": 0, "session_id": "sess-e2e",
            "harness": "antigravity", "tool_name": null, "tool_use_id": null, "turn_id": "turn-1",
            "resource_json": r#"[{"key":"gently.cwd","value":{"stringValue":"/repo/gently"}}]"#,
            "attrs_json": r#"[{"key":"gently.agent_id","value":{"stringValue":"ag-1"}},{"key":"gently.agent_type","value":{"stringValue":"research"}}]"#
        },
        {
            "span_id": "sp-t2", "trace_id": trace_id, "parent_span_id": null,
            "name": "turn:2", "kind": 0, "start_unix_nano": "1700000110000000000",
            "end_unix_nano": "1700000112000000000", "status": 0, "session_id": "sess-e2e",
            "harness": "antigravity", "tool_name": null, "tool_use_id": null, "turn_id": "turn-2",
            "resource_json": r#"[{"key":"gently.cwd","value":{"stringValue":"/repo/gently"}}]"#,
            "attrs_json": "[]"
        }
    ]);
    let stats_json = serde_json::json!([
        {"tool_name": "run_command", "span_count": 1, "error_count": 1, "avg_duration_ms": 1000.0}
    ]);
    let usage_json = serde_json::json!({
        "group_by": ["model"], "groups": [], "totals": {}, "truncated": false, "recorded": false
    });

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for _ in 0..32 {
            listener.set_nonblocking(false).unwrap();
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            if first.contains("GET /stop") {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                break;
            }
            let body = if first.contains("op=turns") {
                turns_json.to_string()
            } else if first.contains("op=stats") {
                stats_json.to_string()
            } else if first.contains("op=usage") {
                usage_json.to_string()
            } else if first.contains("op=trace") && first.contains("page=1") {
                let rows = if first.contains("turn_id=turn-2") {
                    serde_json::json!([spans_json[3]])
                } else {
                    spans_json.clone()
                };
                serde_json::json!({"rows": rows, "next_cursor": null, "complete": true}).to_string()
            } else if first.contains("op=search_metadata") {
                serde_json::json!({
                    "indexed": true,
                    "scope": "span_metadata_only",
                    "source": "collector_metadata",
                    "query": "run_command",
                    "match_count": 1,
                    "matches": [{
                        "trace_id": "22222222222222222222222222222222",
                        "session_id": "mcp-sess",
                        "turn_id": "turn-1",
                        "span_id": "sp-err",
                        "harness": "claude-code",
                        "name": "run_command",
                        "tool_name": "run_command",
                        "tool_category": "shell",
                        "status": "error",
                        "status_code": 2,
                        "cwd": "/repo/gently",
                        "start_iso": "2023-11-14T22:13:20.000Z",
                        "snippet": "run_command shell /repo/gently claude-code error"
                    }]
                })
                .to_string()
            } else if first.contains("op=spans") {
                serde_json::json!([spans_json[1]]).to_string()
            } else {
                "[]".to_string()
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });

    let mut input = handshake();
    for (id, name, args) in [
        (
            2,
            "session_overview",
            serde_json::json!({"trace_id": trace_id}),
        ),
        (
            3,
            "get_waterfall",
            serde_json::json!({"trace_id": trace_id}),
        ),
        (4, "list_errors", serde_json::json!({"trace_id": trace_id})),
        (
            5,
            "get_span_context",
            serde_json::json!({"trace_id": trace_id, "span_id": "sp-err", "window": 2}),
        ),
        (
            6,
            "list_subagents",
            serde_json::json!({"trace_id": trace_id}),
        ),
        (
            7,
            "compare_turns",
            serde_json::json!({"trace_id": trace_id, "turn_a": "1", "turn_b": "-1"}),
        ),
        (
            8,
            "get_turn",
            serde_json::json!({"trace_id": trace_id, "ordinal": -1, "view": "compact"}),
        ),
        (
            9,
            "search_content",
            serde_json::json!({"query": "wrangler"}),
        ),
        (
            10,
            "search_spans",
            serde_json::json!({"query": "run_command"}),
        ),
        (
            11,
            "search_spans",
            serde_json::json!({"query": "run_command", "raw": 1}),
        ),
        (
            12,
            "search_spans",
            serde_json::json!({"query": "wrangler", "limit": 1}),
        ),
        (
            13,
            "search_content",
            serde_json::json!({"query": "wrangler", "shards_only": true}),
        ),
        (
            14,
            "search_content",
            serde_json::json!({"query": "wrangler", "mode": "literal", "regex": true}),
        ),
        (
            15,
            "search_spans",
            serde_json::json!({"query": "wrangler", "last": "7日"}),
        ),
    ] {
        input += &format!(
            "{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let assert = Command::cargo_bin("gently")
        .unwrap()
        .arg("mcp")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_COLLECTOR_URL", &base)
        .env("GENTLY_TOKEN", "t")
        .write_stdin(input)
        .assert()
        .success();

    let _ = std::net::TcpStream::connect(base.trim_start_matches("http://")).map(|mut s| {
        let _ = write!(s, "GET /stop HTTP/1.1\r\nHost: localhost\r\n\r\n");
    });
    server.join().unwrap();

    let out = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let rows: Vec<serde_json::Value> = out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 15); // init + 14 calls

    let parse_text = |idx: usize| -> serde_json::Value {
        assert_eq!(
            rows[idx]["result"]["isError"], false,
            "row {idx}: {}",
            rows[idx]
        );
        serde_json::from_str(rows[idx]["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    let overview = parse_text(1);
    assert_eq!(overview["cwd"], "/repo/gently");
    assert_eq!(overview["models"], serde_json::json!(["gemini-3-pro"]));
    assert_eq!(overview["turn_count"], 2);
    assert_eq!(overview["subagent_count"], 1);
    assert_eq!(overview["error_count"], 1);

    // Waterfall returns plain ASCII text, not JSON
    assert_eq!(rows[2]["result"]["isError"], false);
    let wf = rows[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(wf.contains("tool:run_command"));
    assert!(wf.contains("agent:research"));

    let errors = parse_text(3);
    assert_eq!(errors["count"], 1);
    assert_eq!(errors["errors"][0]["tool_category"], "shell");

    let ctx = parse_text(4);
    assert_eq!(ctx["span"]["span_id"], "sp-err");
    assert_eq!(ctx["ancestors"][0]["span_id"], "sp-t1");
    assert_eq!(ctx["after"][0]["span_id"], "sp-ag");

    let subs = parse_text(5);
    assert_eq!(subs["count"], 1);
    assert_eq!(subs["subagents"][0]["agent_type"], "research");

    let diff = parse_text(6);
    assert_eq!(diff["turn_a"]["turn_id"], "turn-1");
    assert_eq!(diff["turn_b"]["turn_id"], "turn-2");
    assert_eq!(diff["delta"]["tool_count"], -1);

    let last_turn = parse_text(7);
    assert_eq!(last_turn["rows"][0]["span_id"], "sp-t2");
    assert_eq!(
        last_turn["rows"][0]["resource"]["gently.cwd"],
        "/repo/gently"
    );

    // search_content fails closed when raw resolution is not enabled
    assert_eq!(rows[8]["result"]["isError"], true);
    assert!(rows[8]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("not enabled for raw resolution"));

    // search_spans(query=...) searches public span metadata directly via op=search_metadata
    let meta_search = parse_text(9);
    assert_eq!(meta_search["scope"], "span_metadata_only");
    assert_eq!(meta_search["source"], "collector_metadata");
    assert_eq!(meta_search["match_count"], 1);
    assert_eq!(meta_search["matches"][0]["span_id"], "sp-err");

    // search_spans(query=..., raw=1) fails explicitly
    assert_eq!(rows[10]["result"]["isError"], true);
    assert!(rows[10]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("cannot be combined with raw=1"));

    // search_spans(query=..., limit=1) in live fallback scans window > 1 without starving
    let limited_meta = parse_text(11);
    assert_eq!(limited_meta["scope"], "span_metadata_only");

    // search_content rejects semantic flags outside mode='semantic' and contradictory mode/regex
    assert_eq!(rows[12]["result"]["isError"], true);
    assert_eq!(rows[13]["result"]["isError"], true);

    // search_content with non-ASCII time bound returns structured error without crashing server
    assert_eq!(rows[14]["result"]["isError"], true);
    assert!(rows[14]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("invalid time bound"));
}

#[test]
fn search_content_validates_query_and_queries_bounds_and_exclusivity() {
    let dir = tempfile::tempdir().unwrap();
    let too_many: Vec<String> = (0..21).map(|i| format!("query-{i}")).collect();
    let mut input = handshake();
    for (id, args) in [
        (2, serde_json::json!({})),
        (3, serde_json::json!({"query": "one", "queries": ["two"]})),
        (4, serde_json::json!({"queries": []})),
        (5, serde_json::json!({"queries": [123]})),
        (6, serde_json::json!({"queries": too_many})),
        (7, serde_json::json!({"queries": [], "mode": "literal"})),
        (8, serde_json::json!({"queries": [123], "mode": "literal"})),
    ] {
        input += &format!(
            "{}\n",
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"search_content","arguments":args}})
        );
    }
    let out = Command::cargo_bin("gently")
        .unwrap()
        .arg("mcp")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:9")
        .env("GENTLY_TOKEN", "t")
        .write_stdin(input)
        .assert()
        .success();
    let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    let rows: Vec<serde_json::Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 8);
    for (idx, row) in rows.iter().enumerate().skip(1) {
        assert_eq!(row["error"]["code"], -32602, "row {idx}: {row}");
    }
}

#[test]
fn jq_worker_subprocess_isolates_loops_and_alloc_aborts() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = handshake();
    for (id, jq) in [
        (2, "while(true; .) | empty"),
        (3, r#""a" * 100000000000"#),
        (4, "keys | length > 0"),
    ] {
        input += &format!(
            "{}\n",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": "response_fields",
                    "arguments": {"tool": "list_traces", "jq": jq}
                }
            })
        );
    }
    let out = Command::cargo_bin("gently")
        .unwrap()
        .arg("mcp")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:9")
        .env("GENTLY_TOKEN", "t")
        .write_stdin(input)
        .assert()
        .success();
    let text = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    let rows: Vec<serde_json::Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[1]["result"]["isError"], true);
    assert_eq!(rows[2]["result"]["isError"], true);
    assert_eq!(rows[3]["result"]["isError"], false);
    assert_eq!(
        rows[3]["result"]["content"][0]["text"].as_str().unwrap(),
        "true"
    );
}
