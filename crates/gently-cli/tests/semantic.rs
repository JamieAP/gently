#![cfg(unix)]

use age::secrecy::ExposeSecret;
use assert_cmd::Command;
use base64::{engine::general_purpose::STANDARD, Engine};
use gently_raw::{Manifest, OwnerKey, RawContext, Recipient, TrustPin, VerifiedManifest};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

fn mock_collector(
    spans_json: String,
    objects: HashMap<String, String>,
) -> (String, Arc<AtomicUsize>) {
    let raw_fetches = Arc::new(AtomicUsize::new(0));
    let fetches = raw_fetches.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let fetches = fetches.clone();
            let spans_json = spans_json.clone();
            let objects = objects.clone();
            std::thread::spawn(move || {
                let mut stream = stream;
                let mut buf = [0u8; 8192];
                let Ok(n) = stream.read(&mut buf) else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = if let Some(rest) = path.strip_prefix("/v1/raw-values/") {
                    fetches.fetch_add(1, Ordering::Relaxed);
                    let raw_ref = rest.split('?').next().unwrap_or("");
                    match objects.get(raw_ref) {
                        Some(json) => ("200 OK", json.clone()),
                        None => ("404 Not Found", "{}".into()),
                    }
                } else if path.contains("op=spans") {
                    let mut list: Vec<Value> = serde_json::from_str(&spans_json).unwrap();
                    let params_str = path.split_once('?').map_or("", |(_, q)| q);
                    let mut limit_val: Option<usize> = None;
                    let mut offset_val: usize = 0;
                    for kv in params_str.split('&') {
                        if let Some(tid) = kv.strip_prefix("trace_id=") {
                            list.retain(|s| s["trace_id"].as_str() == Some(tid));
                        } else if let Some(name) = kv.strip_prefix("name=") {
                            if name == "turn:*" || name == "turn%3A*" || name == "turn%3a*" {
                                list.retain(|s| {
                                    s["name"].as_str().is_some_and(|n| n.starts_with("turn:"))
                                });
                            }
                        } else if let Some(status) = kv.strip_prefix("status=") {
                            if let Ok(code) = status.parse::<i64>() {
                                list.retain(|s| s["status"].as_i64() == Some(code));
                            }
                        } else if let Some(tool) = kv.strip_prefix("tool_name=") {
                            let decoded = tool.replace("%2C", ",").replace("%2c", ",");
                            let wanted: Vec<&str> = decoded.split(',').collect();
                            list.retain(|s| {
                                s["tool_name"].as_str().is_some_and(|t| wanted.contains(&t))
                            });
                        } else if let Some(since_s) = kv.strip_prefix("since=") {
                            if let Ok(since_n) = since_s.parse::<i64>() {
                                list.retain(|s| {
                                    s["start_unix_nano"]
                                        .as_str()
                                        .and_then(|v| v.parse::<i64>().ok())
                                        .is_some_and(|ts| ts >= since_n)
                                });
                            }
                        } else if let Some(until_s) = kv.strip_prefix("until=") {
                            if let Ok(until_n) = until_s.parse::<i64>() {
                                list.retain(|s| {
                                    s["start_unix_nano"]
                                        .as_str()
                                        .and_then(|v| v.parse::<i64>().ok())
                                        .is_some_and(|ts| ts <= until_n)
                                });
                            }
                        } else if let Some(off) = kv.strip_prefix("offset=") {
                            if let Ok(n) = off.parse::<usize>() {
                                offset_val = n;
                            }
                        } else if let Some(lim) = kv.strip_prefix("limit=") {
                            if let Ok(n) = lim.parse::<usize>() {
                                limit_val = Some(n);
                            }
                        }
                    }
                    if offset_val > 0 {
                        list = list.into_iter().skip(offset_val).collect();
                    }
                    if let Some(n) = limit_val {
                        list.truncate(n);
                    }
                    ("200 OK", serde_json::to_string(&list).unwrap())
                } else if path.contains("op=traces") {
                    let all_traces = vec![
                        json!({"trace_id": "trace-a", "session_id": "sess-a", "cwd": "/workspace/gently", "span_count": 1}),
                        json!({"trace_id": "trace-b", "session_id": "sess-b", "cwd": "/workspace/ui", "span_count": 1}),
                    ];
                    let filtered: Vec<Value> = if let Some(cwd_enc) =
                        path.split('&').find_map(|kv| kv.strip_prefix("cwd="))
                    {
                        let needle = cwd_enc.replace("%2F", "/").replace("%2f", "/");
                        all_traces
                            .into_iter()
                            .filter(|t| {
                                t["cwd"]
                                    .as_str()
                                    .is_some_and(|c| c.contains(needle.as_str()))
                            })
                            .collect()
                    } else {
                        all_traces
                    };
                    ("200 OK", serde_json::to_string(&filtered).unwrap())
                } else {
                    ("404 Not Found", "{}".into())
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            });
        }
    });

    (format!("http://{addr}"), raw_fetches)
}

fn mock_semantic_worker_logged(sock_path: &std::path::Path) -> Arc<std::sync::Mutex<Vec<Value>>> {
    let listener = UnixListener::bind(sock_path).unwrap();
    std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log_bg = log.clone();

    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log_req = log_bg.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut stream = stream;
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        line.clear();
                        continue;
                    }
                    let req: Value = serde_json::from_str(trimmed).unwrap();
                    log_req.lock().unwrap().push(req.clone());
                    let resp = match req["op"].as_str() {
                        Some("health") => json!({
                            "ok": true,
                            "embed_model": "mock/Qwen3-Embedding-0.6B-4bit-DWQ",
                            "rerank_model": "mock/Qwen3-Reranker-0.6B-4bit",
                            "dim": 4,
                            "embed_resolved": true,
                            "rerank_resolved": true,
                            "idle_timeout_s": 900.0,
                            "loaded": {"qwen3-embed-0.6b": true}
                        }),
                        Some("embed") => {
                            let texts = req["texts"].as_array().unwrap();
                            let mut bytes = Vec::with_capacity(texts.len() * 16);
                            for t in texts {
                                let lower = t.as_str().unwrap().to_ascii_lowercase();
                                let vec = if lower.contains("promotion") {
                                    [0.8f32, 0.6, 0.0, 0.0]
                                } else if lower.contains("mutex") || lower.contains("deadlock") {
                                    [1.0f32, 0.0, 0.0, 0.0]
                                } else if lower.contains("palette") || lower.contains("css") {
                                    [0.0f32, 1.0, 0.0, 0.0]
                                } else {
                                    [0.0f32, 0.0, 1.0, 0.0]
                                };
                                for f in vec {
                                    bytes.extend_from_slice(&f.to_le_bytes());
                                }
                            }
                            json!({
                                "ok": true,
                                "model_id": "mock/Qwen3-Embedding-0.6B-4bit-DWQ",
                                "dim": 4,
                                "count": texts.len(),
                                "vectors_f32_b64": STANDARD.encode(bytes),
                            })
                        }
                        Some("rerank") => {
                            let q = req["query"].as_str().unwrap().to_ascii_lowercase();
                            let docs = req["documents"].as_array().unwrap();
                            let scores: Vec<f32> = docs
                                .iter()
                                .map(|d| {
                                    let s = d.as_str().unwrap().to_ascii_lowercase();
                                    if q.contains("rerankwin") && s.contains("promotion") {
                                        0.97
                                    } else if q.contains("rerankwin") {
                                        0.05
                                    } else if (q.contains("mutex") || q.contains("deadlock"))
                                        && (s.contains("mutex") || s.contains("deadlock"))
                                    {
                                        0.94
                                    } else {
                                        0.02
                                    }
                                })
                                .collect();
                            json!({
                                "ok": true,
                                "model_id": "mock/Qwen3-Reranker-0.6B-4bit",
                                "scores": scores,
                            })
                        }
                        _ => json!({"ok": false, "error": "unsupported operation"}),
                    };
                    let mut out = serde_json::to_vec(&resp).unwrap();
                    out.push(b'\n');
                    if stream.write_all(&out).is_err() {
                        break;
                    }
                    let _ = stream.flush();
                    line.clear();
                }
            });
        }
    });
    log
}

fn mock_semantic_worker(sock_path: &std::path::Path) {
    let _ = mock_semantic_worker_logged(sock_path);
}

#[test]
fn hybrid_semantic_search_shards_confidentiality_compaction_and_mcp_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let runtime_dir = state_dir.join("tenants/personal/devices/local");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Seed a v2 SQLite database to verify clean in-place v2 -> v3 migration.
    let db_path = runtime_dir.join("state.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 2;
             CREATE TABLE outbox (id INTEGER PRIMARY KEY AUTOINCREMENT, span_json TEXT NOT NULL, created_unix_nano INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE raw_objects (tenant_id TEXT NOT NULL, raw_ref TEXT NOT NULL, object_json TEXT NOT NULL, created_unix_nano INTEGER NOT NULL, synced INTEGER NOT NULL DEFAULT 0, rejected_status INTEGER, rejected_unix_nano INTEGER, PRIMARY KEY (tenant_id, raw_ref));
             INSERT INTO outbox (span_json, created_unix_nano) VALUES ('{\"preserved_v2_row\":true}', 123);",
        )
        .unwrap();
    }

    // Synthetic keys + verified manifest.
    let reader = gently_raw::generate_device_identity();
    let owner = OwnerKey::generate();
    let manifest = Manifest {
        version: 1,
        tenant_id: "personal".into(),
        key_epoch: 1,
        expires_unix_secs: 4_102_444_800,
        readers: vec![Recipient {
            device_id: "reader".into(),
            key_id: "key".into(),
            recipient: reader.to_public().to_string(),
        }],
    };
    let signed = gently_raw::sign_manifest(manifest, &owner).unwrap();
    let pin = TrustPin {
        tenant_id: "personal".into(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: 1,
        manifest_digest: gently_raw::manifest_digest(&signed.manifest).unwrap(),
    };
    let verified = VerifiedManifest::verify(&signed, &pin).unwrap();

    let manifest_path = dir.path().join("manifest.json");
    let trust_path = dir.path().join("trust.json");
    let id_path = dir.path().join("reader.age");
    std::fs::write(&manifest_path, serde_json::to_vec(&signed).unwrap()).unwrap();
    std::fs::write(&trust_path, serde_json::to_vec(&pin).unwrap()).unwrap();
    let secret_str = reader.to_string();
    std::fs::write(&id_path, secret_str.expose_secret()).unwrap();
    std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let ref_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    let ref_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
    let canary_a = "alpha-canary mutex deadlock fixed cleanly";
    let canary_b = "beta-canary CSS palette colors tweaked";

    let obj_a = gently_raw::seal(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_a.clone(),
            session_id: "sess-a".into(),
            harness: "antigravity".into(),
            event: "PostToolUse".into(),
        },
        BTreeMap::from([("gently.prompt".into(), canary_a.into())]),
        BTreeMap::from([(
            "gently.prompt".into(),
            vec!["spanaaaaaaaa0001".into(), "spanaaaaaaaaaaaa".into()],
        )]),
    )
    .unwrap();
    let obj_b = gently_raw::seal(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_b.clone(),
            session_id: "sess-b".into(),
            harness: "codex".into(),
            event: "PostToolUse".into(),
        },
        BTreeMap::from([("gently.prompt".into(), canary_b.into())]),
        BTreeMap::from([("gently.prompt".into(), vec!["spanbbbbbbbbbbbb".into()])]),
    )
    .unwrap();

    // Ordered newest-first so `--max-spans 1` sees only `spanbbbbbbbbbbbb` from the collector.
    // `spanaaaaaaaa0001` (`PreInvocation`) shares `ref_a` with `spanaaaaaaaaaaaa` (`Bash`) to test dedup.
    let spans_json = json!([
        {
            "span_id": "spanbbbbbbbbbbbb",
            "trace_id": "trace-b",
            "parent_span_id": null,
            "name": "turn:1",
            "kind": 1,
            "start_unix_nano": "1700000200000000000",
            "end_unix_nano": "1700000201000000000",
            "status": 2,
            "session_id": "sess-b",
            "harness": "codex",
            "tool_name": null,
            "tool_use_id": null,
            "turn_id": "t2",
            "resource_json": json!([
                {"key": "gently.tenant_id", "value": {"stringValue": "personal"}},
                {"key": "gently.device_id", "value": {"stringValue": "capture"}},
                {"key": "gently.cwd", "value": {"stringValue": "/workspace/ui"}}
            ]).to_string(),
            "attrs_json": json!([
                {"key": "gently.event", "value": {"stringValue": "Stop"}},
                {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_b}}
            ]).to_string(),
        },
        {
            "span_id": "spanaaaaaaaa0001",
            "trace_id": "trace-a",
            "parent_span_id": null,
            "name": "PreInvocation",
            "kind": 1,
            "start_unix_nano": "1700000100500000000",
            "end_unix_nano": "1700000100500000000",
            "status": 2,
            "session_id": "sess-a",
            "harness": "antigravity",
            "tool_name": "Bash",
            "tool_use_id": "u1",
            "turn_id": "t1",
            "resource_json": json!([
                {"key": "gently.tenant_id", "value": {"stringValue": "personal"}},
                {"key": "gently.device_id", "value": {"stringValue": "capture"}},
                {"key": "gently.cwd", "value": {"stringValue": "/workspace/gently"}}
            ]).to_string(),
            "attrs_json": json!([
                {"key": "gently.event", "value": {"stringValue": "PreToolUse"}},
                {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_a}}
            ]).to_string(),
        },
        {
            "span_id": "spanaaaaaaaaaaaa",
            "trace_id": "trace-a",
            "parent_span_id": null,
            "name": "tool:Bash",
            "kind": 3,
            "start_unix_nano": "1700000100000000000",
            "end_unix_nano": "1700000101000000000",
            "status": 2,
            "session_id": "sess-a",
            "harness": "antigravity",
            "tool_name": "Bash",
            "tool_use_id": "u1",
            "turn_id": "t1",
            "resource_json": json!([
                {"key": "gently.tenant_id", "value": {"stringValue": "personal"}},
                {"key": "gently.device_id", "value": {"stringValue": "capture"}},
                {"key": "gently.cwd", "value": {"stringValue": "/workspace/gently"}}
            ]).to_string(),
            "attrs_json": json!([
                {"key": "gently.event", "value": {"stringValue": "PostToolUse"}},
                {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_a}}
            ]).to_string(),
        }
    ])
    .to_string();

    let mut objects = HashMap::new();
    objects.insert(ref_a, serde_json::to_string(&obj_a).unwrap());
    objects.insert(ref_b, serde_json::to_string(&obj_b).unwrap());
    let (collector_url, raw_fetches) = mock_collector(spans_json, objects);

    let sock_path = state_dir.join("semantic.sock");
    mock_semantic_worker(&sock_path);

    let bin = assert_cmd::cargo::cargo_bin!("gently");
    let run_gently = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .env("GENTLY_STATE_DIR", &state_dir)
            .env("GENTLY_COLLECTOR_URL", &collector_url)
            .env("GENTLY_TOKEN", "synthetic-token")
            .env("GENTLY_CAPTURE_RAW_VALUES", "1")
            .env("GENTLY_RESOLVE_RAW_VALUES", "1")
            .env("GENTLY_RAW_MANIFEST", &manifest_path)
            .env("GENTLY_RAW_TRUST", &trust_path)
            .env("GENTLY_RAW_IDENTITY", &id_path)
            .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
            .output()
            .unwrap()
    };

    // 1. Option A live semantic search scoped to `/workspace/gently` seals partial shard #1 (1 span).
    let live = run_gently(&[
        "search",
        "mutex deadlock",
        "--cwd",
        "/workspace/gently",
        "--semantic",
        "--json",
    ]);
    assert!(
        live.status.success(),
        "live semantic failed: {}",
        String::from_utf8_lossy(&live.stderr)
    );
    let live_json: Value = serde_json::from_slice(&live.stdout).unwrap();
    assert_eq!(live_json["mode"], "semantic");
    assert_eq!(live_json["source"], "hybrid_shards_and_live");
    assert_eq!(live_json["low_confidence"], false);
    assert_eq!(live_json["newly_indexed"], 1);
    assert_eq!(live_json["scanned_spans"], 1);
    assert_eq!(live_json["skipped_duplicates"], 0);
    assert_eq!(live_json["matches"][0]["span_id"], "spanaaaaaaaaaaaa");
    assert!(live_json["matches"][0]["cosine_score"].as_f64().unwrap() > 0.9);
    assert!(live_json["matches"][0]["rerank_prob"].as_f64().unwrap() >= 0.5);

    // Also seal partial shard #2 via `/workspace/ui` so we have 2 partial shards for compaction.
    let live_b = run_gently(&[
        "search",
        "CSS palette",
        "--cwd",
        "/workspace/ui",
        "--semantic",
        "--json",
    ]);
    assert!(live_b.status.success());
    let live_b_json: Value = serde_json::from_slice(&live_b.stdout).unwrap();
    assert_eq!(live_b_json["newly_indexed"], 1);

    // 2. Verify v2 outbox row survived migration and zero plaintext touched disk.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let outbox_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(outbox_cnt, 1);
    }
    for suffix in ["", "-wal", "-shm"] {
        let p = dir
            .path()
            .join("state/tenants/personal/devices/local")
            .join(format!("state.db{suffix}"));
        if p.exists() {
            let bytes = std::fs::read(&p).unwrap();
            for needle in [
                canary_a,
                canary_b,
                "mutex deadlock",
                "CSS palette",
                "fixed cleanly",
            ] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                    "plaintext canary `{needle}` leaked into {}",
                    p.display()
                );
            }
        }
    }

    // 3. `gently semantic status` inspects shard counts without touching collector raw values.
    let status = run_gently(&["semantic", "status", "--json"]);
    assert!(status.status.success());
    let status_json: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status_json["shards"], 2);
    assert_eq!(status_json["partial_shards"], 2);
    assert_eq!(status_json["covered_spans"], 2);
    assert_eq!(status_json["worker_available"], true);

    // 4. Option B `--shards-only` searches sealed shards with ZERO collector raw-value fetches!
    raw_fetches.store(0, Ordering::Relaxed);
    let shards_only = run_gently(&[
        "search",
        "mutex deadlock",
        "--semantic",
        "--shards-only",
        "--json",
    ]);
    assert!(shards_only.status.success());
    let shards_json: Value = serde_json::from_slice(&shards_only.stdout).unwrap();
    assert_eq!(shards_json["source"], "sealed_shards_only");
    assert_eq!(shards_json["low_confidence"], false);
    assert_eq!(shards_json["matches"][0]["span_id"], "spanaaaaaaaaaaaa");
    assert_eq!(raw_fetches.load(Ordering::Relaxed), 0);

    // 4b. Hybrid mode (NO --shards-only, --max-spans 1 seeing only span-b) STILL finds older sealed span-a!
    let hybrid_all = run_gently(&[
        "search",
        "mutex deadlock",
        "--semantic",
        "--max-spans",
        "1",
        "--json",
    ]);
    assert!(hybrid_all.status.success());
    let hybrid_json: Value = serde_json::from_slice(&hybrid_all.stdout).unwrap();
    assert_eq!(hybrid_json["source"], "hybrid_shards_and_live");
    assert_eq!(hybrid_json["shards_searched"], 2);
    assert_eq!(hybrid_json["matches"][0]["span_id"], "spanaaaaaaaaaaaa");
    assert_eq!(raw_fetches.load(Ordering::Relaxed), 0);

    // 5. Off-corpus query triggers calibrated abstention (`low_confidence = true`).
    let off_corpus = run_gently(&[
        "search",
        "completely unrelated astronomy topic",
        "--semantic",
        "--shards-only",
        "--json",
    ]);
    assert!(off_corpus.status.success());
    let off_json: Value = serde_json::from_slice(&off_corpus.stdout).unwrap();
    assert_eq!(off_json["low_confidence"], true);
    assert!(off_json["max_rerank_prob"].as_f64().unwrap() < 0.5);

    // 6. MCP `search_content(mode="semantic")` works and rejects conflicting regex=true cleanly.
    let mcp_input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"search_content","arguments":{"query":"mutex deadlock","mode":"semantic","shards_only":true}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_content","arguments":{"query":"mutex","mode":"semantic","regex":true}}}"#,
        "\n",
    );
    let mcp = Command::new(bin)
        .arg("mcp")
        .env("GENTLY_STATE_DIR", &state_dir)
        .env("GENTLY_COLLECTOR_URL", &collector_url)
        .env("GENTLY_TOKEN", "synthetic-token")
        .env("GENTLY_CAPTURE_RAW_VALUES", "1")
        .env("GENTLY_RESOLVE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", &manifest_path)
        .env("GENTLY_RAW_TRUST", &trust_path)
        .env("GENTLY_RAW_IDENTITY", &id_path)
        .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
        .write_stdin(mcp_input)
        .output()
        .unwrap();
    assert!(mcp.status.success());
    let mcp_lines: Vec<Value> = String::from_utf8(mcp.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(mcp_lines.len(), 3);
    assert_eq!(mcp_lines[1]["result"]["isError"], false);
    let semantic_text = mcp_lines[1]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let semantic_val: Value = serde_json::from_str(semantic_text).unwrap();
    assert_eq!(semantic_val["source"], "sealed_shards_only");
    assert_eq!(semantic_val["matches"][0]["span_id"], "spanaaaaaaaaaaaa");
    assert_eq!(mcp_lines[2]["result"]["isError"], true);
    let err_text = mcp_lines[2]["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(err_text.contains("mode='semantic'"), "{err_text}");

    // 7. `gently semantic index --scope canonical` skips covered, `compact` (2 -> 1), and `clear`.
    let idx = run_gently(&["semantic", "index", "--scope", "canonical", "--json"]);
    assert!(idx.status.success());
    let idx_json: Value = serde_json::from_slice(&idx.stdout).unwrap();
    assert_eq!(idx_json["scope"], "canonical");
    assert_eq!(idx_json["skipped_covered"], 2);
    assert_eq!(idx_json["spans_indexed"], 0);

    // Offline `--shards-only` works WITHOUT GENTLY_TOKEN or running query.sock.
    let offline = Command::new(bin)
        .args([
            "search",
            "mutex deadlock",
            "--semantic",
            "--shards-only",
            "--json",
        ])
        .env("GENTLY_STATE_DIR", &state_dir)
        .env_remove("GENTLY_COLLECTOR_URL")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_RESOLVE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", &manifest_path)
        .env("GENTLY_RAW_TRUST", &trust_path)
        .env("GENTLY_RAW_IDENTITY", &id_path)
        .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
        .output()
        .unwrap();
    assert!(offline.status.success());
    let offline_json: Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(offline_json["source"], "sealed_shards_only");
    assert_eq!(offline_json["matches"][0]["span_id"], "spanaaaaaaaaaaaa");

    let compact = run_gently(&["semantic", "compact", "--json"]);
    assert!(compact.status.success());
    let compact_json: Value = serde_json::from_slice(&compact.stdout).unwrap();
    assert_eq!(compact_json["compacted"], true);
    assert_eq!(compact_json["old_shards"], 2);
    assert_eq!(compact_json["new_shards"], 1);

    // Atomic `--rebuild` leaves existing shards untouched if worker is unreachable.
    let broken_rebuild = Command::new(bin)
        .args(["semantic", "index", "--rebuild", "--json"])
        .env("GENTLY_STATE_DIR", &state_dir)
        .env("GENTLY_COLLECTOR_URL", &collector_url)
        .env("GENTLY_TOKEN", "synthetic-token")
        .env("GENTLY_CAPTURE_RAW_VALUES", "1")
        .env("GENTLY_RESOLVE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", &manifest_path)
        .env("GENTLY_RAW_TRUST", &trust_path)
        .env("GENTLY_RAW_IDENTITY", &id_path)
        .env("GENTLY_SEMANTIC_SOCKET", dir.path().join("missing.sock"))
        .output()
        .unwrap();
    assert!(!broken_rebuild.status.success());
    let status_after = run_gently(&["semantic", "status", "--json"]);
    assert!(status_after.status.success());
    let st_json: Value = serde_json::from_slice(&status_after.stdout).unwrap();
    assert_eq!(st_json["shards"], 1);

    let clear = run_gently(&["semantic", "clear", "--json"]);
    assert!(clear.status.success());
    let clear_json: Value = serde_json::from_slice(&clear.stdout).unwrap();
    assert_eq!(clear_json["shards_removed"], 1);

    // Rebuild with --scope turns indexes only turn:1 (span-b).
    let turns_idx = run_gently(&["semantic", "index", "--scope", "turns", "--json"]);
    assert!(turns_idx.status.success());
    let turns_json: Value = serde_json::from_slice(&turns_idx.stdout).unwrap();
    assert_eq!(turns_json["scope"], "turns");
    assert_eq!(turns_json["spans_indexed"], 1);

    let clear2 = run_gently(&["semantic", "clear", "--json"]);
    assert!(clear2.status.success());
    let clear2_json: Value = serde_json::from_slice(&clear2.stdout).unwrap();
    assert_eq!(clear2_json["shards_removed"], 1);
}

#[test]
fn reranker_promotes_and_sorts_top_k_candidates_descending() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let runtime_dir = state_dir.join("tenants/personal/devices/local");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let reader = gently_raw::generate_device_identity();
    let owner = OwnerKey::generate();
    let manifest = Manifest {
        version: 1,
        tenant_id: "personal".into(),
        key_epoch: 1,
        expires_unix_secs: 4_102_444_800,
        readers: vec![Recipient {
            device_id: "reader".into(),
            key_id: "key".into(),
            recipient: reader.to_public().to_string(),
        }],
    };
    let signed = gently_raw::sign_manifest(manifest, &owner).unwrap();
    let pin = TrustPin {
        tenant_id: "personal".into(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: 1,
        manifest_digest: gently_raw::manifest_digest(&signed.manifest).unwrap(),
    };
    let verified = VerifiedManifest::verify(&signed, &pin).unwrap();

    let manifest_path = dir.path().join("manifest.json");
    let trust_path = dir.path().join("trust.json");
    let id_path = dir.path().join("reader.age");
    std::fs::write(&manifest_path, serde_json::to_vec(&signed).unwrap()).unwrap();
    std::fs::write(&trust_path, serde_json::to_vec(&pin).unwrap()).unwrap();
    std::fs::write(&id_path, reader.to_string().expose_secret()).unwrap();
    std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let ref_hi_cos = "cccccccccccccccccccccccccccccccc".to_string();
    let ref_promo = "dddddddddddddddddddddddddddddddd".to_string();
    let obj_hi_cos = gently_raw::seal(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_hi_cos.clone(),
            session_id: "sess-a".into(),
            harness: "codex".into(),
            event: "Stop".into(),
        },
        BTreeMap::from([("gently.prompt".into(), "mutex lock contention only".into())]),
        BTreeMap::from([("gently.prompt".into(), vec!["spanhighcos11111".into()])]),
    )
    .unwrap();
    let obj_promo = gently_raw::seal(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_promo.clone(),
            session_id: "sess-b".into(),
            harness: "codex".into(),
            event: "Stop".into(),
        },
        BTreeMap::from([("gently.prompt".into(), "promotion exact answer".into())]),
        BTreeMap::from([("gently.prompt".into(), vec!["spanpromo2222222".into()])]),
    )
    .unwrap();

    let spans_json = json!([
        {
            "span_id": "spanhighcos11111",
            "trace_id": "trace-a",
            "parent_span_id": null,
            "name": "turn:1",
            "kind": 1,
            "start_unix_nano": "1700000300000000000",
            "end_unix_nano": null,
            "status": 1,
            "session_id": "sess-a",
            "harness": "codex",
            "tool_name": null,
            "tool_use_id": null,
            "turn_id": "t1",
            "resource_json": serde_json::to_string(&json!([
                {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                {"key":"gently.device_id","value":{"stringValue":"capture"}},
                {"key":"gently.cwd","value":{"stringValue":"/workspace/gently"}}
            ])).unwrap(),
            "attrs_json": serde_json::to_string(&json!([
                {"key": "gently.event", "value": {"stringValue": "Stop"}},
                {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_hi_cos}},
                {"key": "gently.prompt.bytes", "value": {"intValue": "64"}}
            ])).unwrap(),
        },
        {
            "span_id": "spanpromo2222222",
            "trace_id": "trace-b",
            "parent_span_id": null,
            "name": "turn:2",
            "kind": 1,
            "start_unix_nano": "1700000200000000000",
            "end_unix_nano": null,
            "status": 1,
            "session_id": "sess-b",
            "harness": "codex",
            "tool_name": null,
            "tool_use_id": null,
            "turn_id": "t2",
            "resource_json": serde_json::to_string(&json!([
                {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                {"key":"gently.device_id","value":{"stringValue":"capture"}},
                {"key":"gently.cwd","value":{"stringValue":"/workspace/gently"}}
            ])).unwrap(),
            "attrs_json": serde_json::to_string(&json!([
                {"key": "gently.event", "value": {"stringValue": "Stop"}},
                {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_promo}},
                {"key": "gently.prompt.bytes", "value": {"intValue": "64"}}
            ])).unwrap(),
        }
    ]);
    let mut objects = HashMap::new();
    objects.insert(ref_hi_cos, serde_json::to_string(&obj_hi_cos).unwrap());
    objects.insert(ref_promo, serde_json::to_string(&obj_promo).unwrap());
    let (collector_url, _) = mock_collector(spans_json.to_string(), objects);
    let sock_path = state_dir.join("semantic.sock");
    mock_semantic_worker(&sock_path);

    let bin = assert_cmd::cargo::cargo_bin!("gently");
    let run = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .env("GENTLY_STATE_DIR", &state_dir)
            .env("GENTLY_COLLECTOR_URL", &collector_url)
            .env("GENTLY_TOKEN", "synthetic-token")
            .env("GENTLY_CAPTURE_RAW_VALUES", "1")
            .env("GENTLY_RESOLVE_RAW_VALUES", "1")
            .env("GENTLY_RAW_MANIFEST", &manifest_path)
            .env("GENTLY_RAW_TRUST", &trust_path)
            .env("GENTLY_RAW_IDENTITY", &id_path)
            .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
            .output()
            .unwrap()
    };

    assert!(run(&["semantic", "index", "--json"]).status.success());

    // Query `mutex rerankwin`: `spanhighcos11111` has higher cosine (1.0 vs 0.8),
    // but `spanpromo2222222` scores 0.97 vs 0.05 in rerank -> MUST win even at `--limit 1`!
    let top1 = run(&[
        "search",
        "mutex rerankwin",
        "--semantic",
        "--shards-only",
        "--limit",
        "1",
        "--json",
    ]);
    assert!(top1.status.success());
    let top1_json: Value = serde_json::from_slice(&top1.stdout).unwrap();
    assert_eq!(top1_json["matches"].as_array().unwrap().len(), 1);
    assert_eq!(top1_json["matches"][0]["span_id"], "spanpromo2222222");
    assert!(top1_json["matches"][0]["rerank_prob"].as_f64().unwrap() > 0.9);

    let top2 = run(&[
        "search",
        "mutex rerankwin",
        "--semantic",
        "--shards-only",
        "--limit",
        "2",
        "--json",
    ]);
    assert!(top2.status.success());
    let top2_json: Value = serde_json::from_slice(&top2.stdout).unwrap();
    let m = top2_json["matches"].as_array().unwrap();
    assert_eq!(m.len(), 2);
    assert_eq!(m[0]["span_id"], "spanpromo2222222");
    assert_eq!(m[1]["span_id"], "spanhighcos11111");
    assert!(m[0]["rerank_prob"].as_f64().unwrap() > m[1]["rerank_prob"].as_f64().unwrap());
}

#[test]
fn semantic_eval_suite_mcp_batch_and_full_doc_rerank_without_metadata_header() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let runtime_dir = state_dir.join("tenants/personal/devices/local");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let reader = gently_raw::generate_device_identity();
    let owner = OwnerKey::generate();
    let manifest = Manifest {
        version: 1,
        tenant_id: "personal".into(),
        key_epoch: 1,
        expires_unix_secs: 4_102_444_800,
        readers: vec![Recipient {
            device_id: "reader".into(),
            key_id: "key".into(),
            recipient: reader.to_public().to_string(),
        }],
    };
    let signed = gently_raw::sign_manifest(manifest, &owner).unwrap();
    let pin = TrustPin {
        tenant_id: "personal".into(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: 1,
        manifest_digest: gently_raw::manifest_digest(&signed.manifest).unwrap(),
    };
    let verified = VerifiedManifest::verify(&signed, &pin).unwrap();

    let manifest_path = dir.path().join("manifest.json");
    let trust_path = dir.path().join("trust.json");
    let id_path = dir.path().join("reader.age");
    std::fs::write(&manifest_path, serde_json::to_vec(&signed).unwrap()).unwrap();
    std::fs::write(&trust_path, serde_json::to_vec(&pin).unwrap()).unwrap();
    std::fs::write(&id_path, reader.to_string().expose_secret()).unwrap();
    std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let ref_a = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string();
    let ref_b = "ffffffffffffffffffffffffffffffff".to_string();
    let full_prompt_a = format!(
        "<USER_REQUEST>\nResolve mutex lock contention\n</USER_REQUEST>\n{}",
        "diagnostic trace token mutex ".repeat(80)
    );
    let obj_a = gently_raw::seal(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_a.clone(),
            session_id: "sess-a".into(),
            harness: "claude-code".into(),
            event: "Stop".into(),
        },
        BTreeMap::from([("gently.prompt".into(), full_prompt_a)]),
        BTreeMap::from([("gently.prompt".into(), vec!["span-eval-a".into()])]),
    )
    .unwrap();
    let obj_b = gently_raw::seal(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_b.clone(),
            session_id: "sess-b".into(),
            harness: "codex".into(),
            event: "Stop".into(),
        },
        BTreeMap::from([(
            "gently.prompt".into(),
            "promotion exact answer CSS palette".into(),
        )]),
        BTreeMap::from([("gently.prompt".into(), vec!["span-eval-b".into()])]),
    )
    .unwrap();

    let spans_json = json!([
        {
            "span_id": "span-eval-a",
            "trace_id": "trace-a",
            "parent_span_id": null,
            "name": "turn:1",
            "kind": 1,
            "start_unix_nano": "1700000300000000000",
            "end_unix_nano": null,
            "status": 1,
            "session_id": "sess-a",
            "harness": "claude-code",
            "tool_name": null,
            "tool_use_id": null,
            "turn_id": "t1",
            "resource_json": serde_json::to_string(&json!([
                {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                {"key":"gently.device_id","value":{"stringValue":"capture"}},
                {"key":"gently.cwd","value":{"stringValue":"/workspace/gently"}}
            ])).unwrap(),
            "attrs_json": serde_json::to_string(&json!([
                {"key": "gently.event", "value": {"stringValue": "Stop"}},
                {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_a}}
            ])).unwrap(),
        },
        {
            "span_id": "span-eval-b",
            "trace_id": "trace-b",
            "parent_span_id": null,
            "name": "turn:2",
            "kind": 1,
            "start_unix_nano": "1700000400000000000",
            "end_unix_nano": null,
            "status": 1,
            "session_id": "sess-b",
            "harness": "codex",
            "tool_name": null,
            "tool_use_id": null,
            "turn_id": "t2",
            "resource_json": serde_json::to_string(&json!([
                {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                {"key":"gently.device_id","value":{"stringValue":"capture"}},
                {"key":"gently.cwd","value":{"stringValue":"/workspace/ui"}}
            ])).unwrap(),
            "attrs_json": serde_json::to_string(&json!([
                {"key": "gently.event", "value": {"stringValue": "Stop"}},
                {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_b}}
            ])).unwrap(),
        }
    ]);

    let mut objects = HashMap::new();
    objects.insert(ref_a, serde_json::to_string(&obj_a).unwrap());
    objects.insert(ref_b, serde_json::to_string(&obj_b).unwrap());
    let (collector_url, _) = mock_collector(spans_json.to_string(), objects);
    let sock_path = state_dir.join("semantic.sock");
    let worker_log = mock_semantic_worker_logged(&sock_path);

    let bin = assert_cmd::cargo::cargo_bin!("gently");
    let run = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .env("GENTLY_STATE_DIR", &state_dir)
            .env("GENTLY_COLLECTOR_URL", &collector_url)
            .env("GENTLY_TOKEN", "synthetic-token")
            .env("GENTLY_CAPTURE_RAW_VALUES", "1")
            .env("GENTLY_RESOLVE_RAW_VALUES", "1")
            .env("GENTLY_RAW_MANIFEST", &manifest_path)
            .env("GENTLY_RAW_TRUST", &trust_path)
            .env("GENTLY_RAW_IDENTITY", &id_path)
            .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
            .output()
            .unwrap()
    };

    assert!(run(&["semantic", "index", "--json"]).status.success());

    // Clear worker log before running `semantic eval` to inspect exact eval RPC traffic.
    worker_log.lock().unwrap().clear();
    let suite_path = dir.path().join("eval-suite.json");
    std::fs::write(
        &suite_path,
        serde_json::to_vec(&json!({
            "queries": [
                {
                    "id": "q-mutex",
                    "query": "mutex lock contention",
                    "expected_trace_id": "trace-a",
                    "expected_terms": ["mutex contention", "diagnostic trace"]
                },
                {
                    "id": "q-rerank",
                    "query": "mutex rerankwin",
                    "expected_trace_id": "trace-b",
                    "expected_cwd": "/workspace/ui"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let eval_out = run(&[
        "semantic",
        "eval",
        suite_path.to_str().unwrap(),
        "--shards-only",
        "--json",
    ]);
    assert!(
        eval_out.status.success(),
        "eval stderr: {}",
        String::from_utf8_lossy(&eval_out.stderr)
    );
    let eval_json: Value = serde_json::from_slice(&eval_out.stdout).unwrap();
    assert_eq!(eval_json["evaluated"], true);
    assert_eq!(eval_json["include_snippets"], false);
    assert_eq!(eval_json["metrics"]["hit_at_1"], 1.0);
    assert_eq!(eval_json["metrics"]["mrr"], 1.0);
    assert_eq!(eval_json["metrics"]["rerank_promoted_top1_count"], 1);
    assert!(
        eval_json["cases"][0]["matches"][0].get("snippet").is_none(),
        "default eval must omit plaintext snippets"
    );

    let eval_snips = run(&[
        "semantic",
        "eval",
        suite_path.to_str().unwrap(),
        "--shards-only",
        "--include-snippets",
        "--json",
    ]);
    assert!(eval_snips.status.success());
    let snips_json: Value = serde_json::from_slice(&eval_snips.stdout).unwrap();
    assert!(snips_json["cases"][0]["matches"][0]["snippet"]
        .as_str()
        .is_some());

    // Inspect worker calls from the eval run: full docs (no metadata header) + non-empty rerank instruction.
    {
        let log = worker_log.lock().unwrap();
        let reranks: Vec<&Value> = log.iter().filter(|r| r["op"] == "rerank").collect();
        assert!(!reranks.is_empty());
        for rr in &reranks {
            assert!(rr["instruction"].as_str().is_some_and(|s| !s.is_empty()));
            for doc in rr["documents"].as_array().unwrap() {
                let s = doc.as_str().unwrap();
                assert!(!s.contains("span="), "metadata header leaked into doc: {s}");
                assert!(
                    !s.contains("workspace="),
                    "metadata header leaked into doc: {s}"
                );
            }
        }
        assert!(reranks.iter().any(|rr| {
            rr["documents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d.as_str().unwrap().len() > 2000)
        }));
    }

    // MCP `search_content` batch queries work in both semantic and literal modes!
    let mcp_input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"search_content","arguments":{"queries":["mutex contention","CSS palette"],"mode":"semantic","shards_only":true}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_content","arguments":{"queries":["diagnostic trace","CSS palette"],"mode":"literal"}}}"#,
        "\n",
    );
    let mcp = Command::new(bin)
        .arg("mcp")
        .env("GENTLY_STATE_DIR", &state_dir)
        .env("GENTLY_COLLECTOR_URL", &collector_url)
        .env("GENTLY_TOKEN", "synthetic-token")
        .env("GENTLY_CAPTURE_RAW_VALUES", "1")
        .env("GENTLY_RESOLVE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", &manifest_path)
        .env("GENTLY_RAW_TRUST", &trust_path)
        .env("GENTLY_RAW_IDENTITY", &id_path)
        .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
        .write_stdin(mcp_input)
        .output()
        .unwrap();
    assert!(mcp.status.success());
    let mcp_lines: Vec<Value> = String::from_utf8(mcp.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(mcp_lines.len(), 3);
    let sem_batch: Value = serde_json::from_str(
        mcp_lines[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sem_batch["mode"], "semantic");
    assert_eq!(sem_batch["query_count"], 2);
    assert_eq!(sem_batch["results"][0]["matches"][0]["trace_id"], "trace-a");
    assert_eq!(sem_batch["results"][1]["matches"][0]["trace_id"], "trace-b");

    let lit_batch: Value = serde_json::from_str(
        mcp_lines[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(lit_batch["mode"], "literal");
    assert_eq!(lit_batch["query_count"], 2);
    assert_eq!(lit_batch["results"][0]["matches"][0]["trace_id"], "trace-a");
    assert_eq!(lit_batch["results"][1]["matches"][0]["trace_id"], "trace-b");
}

#[test]
fn watermark_coverage_chunked_bulk_and_eval_hit_at_10_invariants() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let runtime_dir = state_dir.join("tenants/personal/devices/local");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let reader = gently_raw::generate_device_identity();
    let owner = OwnerKey::generate();
    let manifest = Manifest {
        version: 1,
        tenant_id: "personal".into(),
        key_epoch: 1,
        expires_unix_secs: 4_102_444_800,
        readers: vec![Recipient {
            device_id: "reader".into(),
            key_id: "key".into(),
            recipient: reader.to_public().to_string(),
        }],
    };
    let signed = gently_raw::sign_manifest(manifest, &owner).unwrap();
    let pin = TrustPin {
        tenant_id: "personal".into(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: 1,
        manifest_digest: gently_raw::manifest_digest(&signed.manifest).unwrap(),
    };
    let verified = VerifiedManifest::verify(&signed, &pin).unwrap();

    let manifest_path = dir.path().join("manifest.json");
    let trust_path = dir.path().join("trust.json");
    let id_path = dir.path().join("reader.age");
    std::fs::write(&manifest_path, serde_json::to_vec(&signed).unwrap()).unwrap();
    std::fs::write(&trust_path, serde_json::to_vec(&pin).unwrap()).unwrap();
    std::fs::write(&id_path, reader.to_string().expose_secret()).unwrap();
    std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let seal_prompt = |session_id: &str, raw_ref: &str, span_id: &str, prompt: &str| {
        gently_raw::seal(
            &verified,
            RawContext {
                tenant_id: "personal".into(),
                device_id: "capture".into(),
                key_epoch: 1,
                raw_ref: raw_ref.into(),
                session_id: session_id.into(),
                harness: "claude-code".into(),
                event: "Stop".into(),
            },
            BTreeMap::from([("gently.prompt".into(), prompt.into())]),
            BTreeMap::from([("gently.prompt".into(), vec![span_id.into()])]),
        )
        .unwrap()
    };

    // Seed two small turns (t1 recent, t2 older) + one >256 KiB chunked turn (t3 newest).
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let ts_old = (now_ns - 14 * 86_400 * 1_000_000_000).to_string(); // 14d ago (outside --last 7d)
    let ts_recent = (now_ns - 2 * 3_600 * 1_000_000_000).to_string(); // 2h ago
    let ts_chunk = (now_ns - 60 * 1_000_000_000).to_string(); // 1m ago

    let ref_old = "33333333333333333333333333333331".to_string();
    let obj_old = seal_prompt(
        "sess-old",
        &ref_old,
        "span-w-old",
        "investigate css palette styling regression in theme",
    );

    let ref_recent = "33333333333333333333333333333332".to_string();
    let obj_recent = seal_prompt(
        "sess-rec",
        &ref_recent,
        "span-w-rec",
        "fix mutex deadlock retry loop cleanly",
    );

    let ref_chunk_manifest = "33333333333333333333333333333333".to_string();
    let big_body = format!("chunkedturnsentinel {} end", "x".repeat(300 * 1024));
    let mut fields_chunk = BTreeMap::new();
    fields_chunk.insert("gently.assistant".to_string(), big_body.clone());
    let mut bindings_chunk = BTreeMap::new();
    bindings_chunk.insert(
        "gently.assistant".to_string(),
        vec!["span-w-chunk".to_string()],
    );
    let chunk_ctx = RawContext {
        tenant_id: "personal".into(),
        device_id: "capture".into(),
        key_epoch: verified.manifest().key_epoch,
        raw_ref: ref_chunk_manifest.clone(),
        session_id: "sess-chunk".into(),
        harness: "antigravity".into(),
        event: "Stop".into(),
    };
    let mut sealed_chunk_objs =
        gently_raw::seal_chunked(&verified, chunk_ctx, fields_chunk, bindings_chunk).unwrap();
    let manifest_obj = sealed_chunk_objs.pop().unwrap();
    let mut objects = HashMap::new();
    objects.insert(ref_old.clone(), serde_json::to_string(&obj_old).unwrap());
    objects.insert(
        ref_recent.clone(),
        serde_json::to_string(&obj_recent).unwrap(),
    );
    objects.insert(
        ref_chunk_manifest.clone(),
        serde_json::to_string(&manifest_obj).unwrap(),
    );
    for cobj in sealed_chunk_objs {
        objects.insert(
            cobj.context.raw_ref.clone(),
            serde_json::to_string(&cobj).unwrap(),
        );
    }

    // Also seed 4 filler spans so eval --limit 3 can test a rank > 3 hit in hit@10 / mrr.
    let mut extra_spans = Vec::new();
    for i in 0..4usize {
        let r = format!("4444444444444444444444444444444{i}");
        let sid = format!("span-fill-{i}");
        let o = seal_prompt(
            &format!("sess-f-{i}"),
            &r,
            &sid,
            &format!("mutex lock contention filler note number {i}"),
        );
        objects.insert(r.clone(), serde_json::to_string(&o).unwrap());
        extra_spans.push(json!({
            "span_id": sid,
            "trace_id": format!("trace-f-{i}"),
            "parent_span_id": null,
            "name": "turn:1",
            "kind": 1,
            "start_unix_nano": (now_ns - ((3 + i as u128) * 3_600 * 1_000_000_000)).to_string(),
            "end_unix_nano": null,
            "status": 1,
            "session_id": format!("sess-f-{i}"),
            "harness": "claude-code",
            "tool_name": null,
            "tool_use_id": null,
            "turn_id": "t-f",
            "resource_json": serde_json::to_string(&json!([
                {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                {"key":"gently.device_id","value":{"stringValue":"capture"}},
                {"key":"gently.cwd","value":{"stringValue":"/workspace/filler"}}
            ])).unwrap(),
            "attrs_json": serde_json::to_string(&json!([
                {"key": "gently.event", "value": {"stringValue": "Stop"}},
                {"key": "gently.prompt.raw_ref", "value": {"stringValue": r}}
            ])).unwrap(),
        }));
    }

    // Order spans newest first as collector returns.
    let mut all_spans = vec![
        json!({
            "span_id": "span-w-chunk",
            "trace_id": "trace-chunk",
            "parent_span_id": null,
            "name": "turn:1",
            "kind": 1,
            "start_unix_nano": ts_chunk,
            "end_unix_nano": null,
            "status": 1,
            "session_id": "sess-chunk",
            "harness": "antigravity",
            "tool_name": null,
            "tool_use_id": null,
            "turn_id": "t-chunk",
            "resource_json": serde_json::to_string(&json!([
                {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                {"key":"gently.device_id","value":{"stringValue":"capture"}},
                {"key":"gently.cwd","value":{"stringValue":"/workspace/gently"}}
            ])).unwrap(),
            "attrs_json": serde_json::to_string(&json!([
                {"key": "gently.event", "value": {"stringValue": "Stop"}},
                {"key": "gently.assistant.raw_ref", "value": {"stringValue": ref_chunk_manifest}},
                {"key": "gently.assistant.bytes", "value": {"stringValue": big_body.len().to_string()}}
            ])).unwrap(),
        }),
        json!({
            "span_id": "span-w-rec",
            "trace_id": "trace-rec",
            "parent_span_id": null,
            "name": "turn:1",
            "kind": 1,
            "start_unix_nano": ts_recent,
            "end_unix_nano": null,
            "status": 1,
            "session_id": "sess-rec",
            "harness": "claude-code",
            "tool_name": null,
            "tool_use_id": null,
            "turn_id": "t-rec",
            "resource_json": serde_json::to_string(&json!([
                {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                {"key":"gently.device_id","value":{"stringValue":"capture"}},
                {"key":"gently.cwd","value":{"stringValue":"/workspace/gently"}}
            ])).unwrap(),
            "attrs_json": serde_json::to_string(&json!([
                {"key": "gently.event", "value": {"stringValue": "Stop"}},
                {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_recent}}
            ])).unwrap(),
        }),
    ];
    all_spans.extend(extra_spans);
    all_spans.push(json!({
        "span_id": "span-w-old",
        "trace_id": "trace-old",
        "parent_span_id": null,
        "name": "turn:1",
        "kind": 1,
        "start_unix_nano": ts_old,
        "end_unix_nano": null,
        "status": 1,
        "session_id": "sess-old",
        "harness": "claude-code",
        "tool_name": null,
        "tool_use_id": null,
        "turn_id": "t-old",
        "resource_json": serde_json::to_string(&json!([
            {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
            {"key":"gently.device_id","value":{"stringValue":"capture"}},
            {"key":"gently.cwd","value":{"stringValue":"/workspace/old"}}
        ])).unwrap(),
        "attrs_json": serde_json::to_string(&json!([
            {"key": "gently.event", "value": {"stringValue": "Stop"}},
            {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_old}}
        ])).unwrap(),
    }));

    let (collector_url, _) = mock_collector(serde_json::to_string(&all_spans).unwrap(), objects);
    let sock_path = state_dir.join("semantic.sock");
    mock_semantic_worker(&sock_path);

    let bin = assert_cmd::cargo::cargo_bin!("gently");
    let run = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .env("GENTLY_STATE_DIR", &state_dir)
            .env("GENTLY_COLLECTOR_URL", &collector_url)
            .env("GENTLY_TOKEN", "synthetic-token")
            .env("GENTLY_CAPTURE_RAW_VALUES", "1")
            .env("GENTLY_RESOLVE_RAW_VALUES", "1")
            .env("GENTLY_RAW_MANIFEST", &manifest_path)
            .env("GENTLY_RAW_TRUST", &trust_path)
            .env("GENTLY_RAW_IDENTITY", &id_path)
            .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
            .output()
            .unwrap()
    };

    // 1. Truncated live search (`--max-spans 1`) MUST NOT write global watermark.
    let trunc_live = run(&[
        "search",
        "chunkedturnsentinel",
        "--semantic",
        "--max-spans",
        "1",
        "--json",
    ]);
    assert!(trunc_live.status.success());
    let trunc_json: Value = serde_json::from_slice(&trunc_live.stdout).unwrap();
    assert_eq!(trunc_json["coverage_complete"], false);
    assert!(trunc_json["watermark_newest_iso"].is_null());

    // 2. Filtered index (`--last 7d`) MUST NOT write global watermark.
    let idx_7d = run(&["semantic", "index", "--last", "7d", "--json"]);
    assert!(idx_7d.status.success());
    let idx_7d_json: Value = serde_json::from_slice(&idx_7d.stdout).unwrap();
    assert!(idx_7d_json["watermark_newest_iso"].is_null());
    let status_7d: Value =
        serde_json::from_slice(&run(&["semantic", "status", "--json"]).stdout).unwrap();
    assert!(status_7d["models"][0]["watermark_newest_iso"].is_null());

    // Clear shards from partial probes, then run a full global index: MUST set watermark AND index
    // the >256 KiB chunked turn through bulk stanza Pass A/B!
    assert!(run(&["semantic", "clear", "--json"]).status.success());
    let idx_full = run(&["semantic", "index", "--json"]);
    assert!(
        idx_full.status.success(),
        "full index stderr: {}",
        String::from_utf8_lossy(&idx_full.stderr)
    );
    let idx_full_json: Value = serde_json::from_slice(&idx_full.stdout).unwrap();
    assert_eq!(idx_full_json["skipped_oversized"], 0);
    assert!(idx_full_json["watermark_newest_iso"].is_string());

    // Chunked turn is searchable from sealed shards without re-fetching raw values!
    let chunk_search: Value = serde_json::from_slice(
        &run(&[
            "search",
            "chunkedturnsentinel",
            "--semantic",
            "--shards-only",
            "--json",
        ])
        .stdout,
    )
    .unwrap();
    assert_eq!(chunk_search["coverage_complete"], true);
    assert_eq!(chunk_search["matches"][0]["span_id"], "span-w-chunk");

    // 4. Time-windowed `--last 7d` query also reports `coverage_complete: true`!
    let win_search: Value = serde_json::from_slice(
        &run(&[
            "search",
            "mutex deadlock",
            "--semantic",
            "--last",
            "7d",
            "--json",
        ])
        .stdout,
    )
    .unwrap();
    assert_eq!(win_search["coverage_complete"], true);

    // 5. Filtered `--rebuild --cwd /workspace/gently` clears prior global watermark.
    let filtered_rebuild: Value = serde_json::from_slice(
        &run(&[
            "semantic",
            "index",
            "--rebuild",
            "--cwd",
            "/workspace/gently",
            "--json",
        ])
        .stdout,
    )
    .unwrap();
    assert!(filtered_rebuild["watermark_newest_iso"].is_null());
    let status_rebuilt: Value =
        serde_json::from_slice(&run(&["semantic", "status", "--json"]).stdout).unwrap();
    assert!(status_rebuilt["models"][0]["watermark_newest_iso"].is_null());

    // Restore full index so all 7 docs exist for eval --limit 3 test.
    assert!(run(&["semantic", "index", "--rebuild", "--json"])
        .status
        .success());

    // 6. `semantic eval --limit 3` retains hit_at_10 / mrr beyond rank 3 (while emitting max 3 matches).
    let suite_path = dir.path().join("eval-limit3.json");
    std::fs::write(
        &suite_path,
        serde_json::to_vec(&json!({
            "queries": [
                {
                    "id": "q-limit3",
                    "query": "mutex lock contention",
                    "expected_trace_id": "trace-rec"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let eval_out = run(&[
        "semantic",
        "eval",
        suite_path.to_str().unwrap(),
        "--shards-only",
        "--limit",
        "3",
        "--json",
    ]);
    assert!(eval_out.status.success());
    let eval_json: Value = serde_json::from_slice(&eval_out.stdout).unwrap();
    assert!(eval_json["cases"][0]["matches"].as_array().unwrap().len() <= 3);
    assert_eq!(eval_json["metrics"]["hit_at_10"], 1.0);
    assert!(eval_json["metrics"]["mrr"].as_f64().unwrap() > 0.0);
}

#[test]
fn pagination_500_of_501_turn_fill_error_and_partial_multi_manifest_regressions() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let runtime_dir = state_dir.join("tenants/personal/devices/local");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let reader = gently_raw::generate_device_identity();
    let owner = OwnerKey::generate();
    let manifest = Manifest {
        version: 1,
        tenant_id: "personal".into(),
        key_epoch: 1,
        expires_unix_secs: 4_102_444_800,
        readers: vec![Recipient {
            device_id: "reader".into(),
            key_id: "key".into(),
            recipient: reader.to_public().to_string(),
        }],
    };
    let signed = gently_raw::sign_manifest(manifest, &owner).unwrap();
    let pin = TrustPin {
        tenant_id: "personal".into(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: 1,
        manifest_digest: gently_raw::manifest_digest(&signed.manifest).unwrap(),
    };
    let verified = VerifiedManifest::verify(&signed, &pin).unwrap();
    let manifest_path = dir.path().join("manifest.json");
    let trust_path = dir.path().join("trust.json");
    let id_path = dir.path().join("reader.age");
    std::fs::write(&manifest_path, serde_json::to_vec(&signed).unwrap()).unwrap();
    std::fs::write(&trust_path, serde_json::to_vec(&pin).unwrap()).unwrap();
    std::fs::write(&id_path, reader.to_string().expose_secret()).unwrap();
    std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let sock_path = state_dir.join("semantic.sock");
    mock_semantic_worker(&sock_path);
    let bin = assert_cmd::cargo::cargo_bin!("gently");

    // Case A: 501 spans with `--max-spans 500` MUST report `coverage_complete: false`.
    let mut objs_501 = HashMap::new();
    for chunk_idx in 0..16usize {
        let start = chunk_idx * 32;
        let end = ((chunk_idx + 1) * 32).min(501);
        if start >= end {
            break;
        }
        let ref_k = format!("666666666666666666666666666666{chunk_idx:02}");
        let chunk_ids: Vec<String> = (start..end).map(|i| format!("sp-501-{i:03}")).collect();
        let obj_k = gently_raw::seal(
            &verified,
            RawContext {
                tenant_id: "personal".into(),
                device_id: "capture".into(),
                key_epoch: 1,
                raw_ref: ref_k.clone(),
                session_id: "sess-501".into(),
                harness: "claude-code".into(),
                event: "Stop".into(),
            },
            BTreeMap::from([(
                "gently.prompt".into(),
                format!("pagination 501 boundary mutex lock check group {chunk_idx}"),
            )]),
            BTreeMap::from([("gently.prompt".into(), chunk_ids)]),
        )
        .unwrap();
        objs_501.insert(ref_k, serde_json::to_string(&obj_k).unwrap());
    }
    let spans_501: Vec<Value> = (0..501usize)
        .rev()
        .map(|i| {
            let chunk_idx = i / 32;
            let ref_k = format!("666666666666666666666666666666{chunk_idx:02}");
            json!({
                "span_id": format!("sp-501-{i:03}"),
                "trace_id": format!("tr-501-{i:03}"),
                "parent_span_id": null,
                "name": "turn:1",
                "kind": 1,
                "start_unix_nano": format!("{}", 1_700_000_000_000_000_000i64 + (i as i64) * 1000),
                "end_unix_nano": null,
                "status": 1,
                "session_id": "sess-501",
                "harness": "claude-code",
                "tool_name": null,
                "tool_use_id": null,
                "turn_id": "t1",
                "resource_json": serde_json::to_string(&json!([
                    {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                    {"key":"gently.device_id","value":{"stringValue":"capture"}}
                ])).unwrap(),
                "attrs_json": serde_json::to_string(&json!([
                    {"key": "gently.event", "value": {"stringValue": "Stop"}},
                    {"key": "gently.prompt.raw_ref", "value": {"stringValue": ref_k}}
                ])).unwrap(),
            })
        })
        .collect();
    let (url_501, _) = mock_collector(serde_json::to_string(&spans_501).unwrap(), objs_501);
    let out_501 = Command::new(bin)
        .args([
            "search",
            "pagination",
            "--semantic",
            "--max-spans",
            "500",
            "--json",
        ])
        .env("GENTLY_STATE_DIR", &state_dir)
        .env("GENTLY_COLLECTOR_URL", &url_501)
        .env("GENTLY_TOKEN", "synthetic-token")
        .env("GENTLY_CAPTURE_RAW_VALUES", "1")
        .env("GENTLY_RESOLVE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", &manifest_path)
        .env("GENTLY_RAW_TRUST", &trust_path)
        .env("GENTLY_RAW_IDENTITY", &id_path)
        .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
        .output()
        .unwrap();
    assert!(out_501.status.success());
    let j_501: Value = serde_json::from_slice(&out_501.stdout).unwrap();
    assert_eq!(j_501["coverage_complete"], false);

    // Case B: Exact `turn:*` budget fill (`--max-spans 2`) when an unindexed `status=2` error span exists
    // MUST probe `status=2` and report `coverage_complete: false`.
    let state_b = dir.path().join("state-b");
    std::fs::create_dir_all(state_b.join("tenants/personal/devices/local")).unwrap();
    std::fs::set_permissions(&state_b, std::fs::Permissions::from_mode(0o700)).unwrap();
    let ref_t = "77777777777777777777777777777701".to_string();
    let ref_e = "77777777777777777777777777777702".to_string();
    let obj_t = gently_raw::seal(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_t.clone(),
            session_id: "sess-b".into(),
            harness: "claude-code".into(),
            event: "Stop".into(),
        },
        BTreeMap::from([("gently.prompt".into(), "turn fill exact probe test".into())]),
        BTreeMap::from([("gently.prompt".into(), vec!["sp-t1".into(), "sp-t2".into()])]),
    )
    .unwrap();
    let obj_e = gently_raw::seal(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_e.clone(),
            session_id: "sess-b".into(),
            harness: "claude-code".into(),
            event: "PostToolUseFailure".into(),
        },
        BTreeMap::from([(
            "gently.error".into(),
            "unindexed failure sentinel error".into(),
        )]),
        BTreeMap::from([("gently.error".into(), vec!["sp-err".into()])]),
    )
    .unwrap();
    let spans_b = json!([
        {
            "span_id": "sp-t2", "trace_id": "tr-b2", "parent_span_id": null, "name": "turn:2", "kind": 1,
            "start_unix_nano": "1700000003000000000", "end_unix_nano": null, "status": 1,
            "session_id": "sess-b", "harness": "claude-code", "tool_name": null, "tool_use_id": null, "turn_id": "t2",
            "resource_json": "[{\"key\":\"gently.tenant_id\",\"value\":{\"stringValue\":\"personal\"}},{\"key\":\"gently.device_id\",\"value\":{\"stringValue\":\"capture\"}}]",
            "attrs_json": serde_json::to_string(&json!([{"key":"gently.prompt.raw_ref","value":{"stringValue":ref_t}}])).unwrap(),
        },
        {
            "span_id": "sp-t1", "trace_id": "tr-b1", "parent_span_id": null, "name": "turn:1", "kind": 1,
            "start_unix_nano": "1700000002000000000", "end_unix_nano": null, "status": 1,
            "session_id": "sess-b", "harness": "claude-code", "tool_name": null, "tool_use_id": null, "turn_id": "t1",
            "resource_json": "[{\"key\":\"gently.tenant_id\",\"value\":{\"stringValue\":\"personal\"}},{\"key\":\"gently.device_id\",\"value\":{\"stringValue\":\"capture\"}}]",
            "attrs_json": serde_json::to_string(&json!([{"key":"gently.prompt.raw_ref","value":{"stringValue":ref_t}}])).unwrap(),
        },
        {
            "span_id": "sp-err", "trace_id": "tr-be", "parent_span_id": null, "name": "tool:Bash", "kind": 3,
            "start_unix_nano": "1700000001000000000", "end_unix_nano": null, "status": 2,
            "session_id": "sess-b", "harness": "claude-code", "tool_name": "Bash", "tool_use_id": null, "turn_id": "t1",
            "resource_json": "[{\"key\":\"gently.tenant_id\",\"value\":{\"stringValue\":\"personal\"}},{\"key\":\"gently.device_id\",\"value\":{\"stringValue\":\"capture\"}}]",
            "attrs_json": serde_json::to_string(&json!([{"key":"gently.error.raw_ref","value":{"stringValue":ref_e}}])).unwrap(),
        }
    ]);
    let mut objs_b = HashMap::new();
    objs_b.insert(ref_t, serde_json::to_string(&obj_t).unwrap());
    objs_b.insert(ref_e, serde_json::to_string(&obj_e).unwrap());
    let (url_b, _) = mock_collector(serde_json::to_string(&spans_b).unwrap(), objs_b);
    let out_b = Command::new(bin)
        .args(["search", "turn", "--semantic", "--max-spans", "2", "--json"])
        .env("GENTLY_STATE_DIR", &state_b)
        .env("GENTLY_COLLECTOR_URL", &url_b)
        .env("GENTLY_TOKEN", "synthetic-token")
        .env("GENTLY_CAPTURE_RAW_VALUES", "1")
        .env("GENTLY_RESOLVE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", &manifest_path)
        .env("GENTLY_RAW_TRUST", &trust_path)
        .env("GENTLY_RAW_IDENTITY", &id_path)
        .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
        .output()
        .unwrap();
    assert!(out_b.status.success());
    let j_b: Value = serde_json::from_slice(&out_b.stdout).unwrap();
    assert_eq!(j_b["coverage_complete"], false);

    // Case C: Multi-manifest chunked row with one missing chunk MUST be skipped rather than sealed
    // under the full `raw_refs_key`.
    let state_c = dir.path().join("state-c");
    std::fs::create_dir_all(state_c.join("tenants/personal/devices/local")).unwrap();
    std::fs::set_permissions(&state_c, std::fs::Permissions::from_mode(0o700)).unwrap();
    let ref_p = "88888888888888888888888888888801".to_string();
    let ref_a = "88888888888888888888888888888802".to_string();
    let mut prompt_objs = gently_raw::seal_chunked(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_p.clone(),
            session_id: "sess-mm".into(),
            harness: "antigravity".into(),
            event: "Stop".into(),
        },
        BTreeMap::from([("gently.prompt".into(), "p ".repeat(150 * 1024))]),
        BTreeMap::from([("gently.prompt".into(), vec!["sp-mm".into()])]),
    )
    .unwrap();
    let prompt_manifest = prompt_objs.pop().unwrap();
    let mut asst_objs = gently_raw::seal_chunked(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_a.clone(),
            session_id: "sess-mm".into(),
            harness: "antigravity".into(),
            event: "Stop".into(),
        },
        BTreeMap::from([("gently.assistant".into(), "a ".repeat(150 * 1024))]),
        BTreeMap::from([("gently.assistant".into(), vec!["sp-mm".into()])]),
    )
    .unwrap();
    let asst_manifest = asst_objs.pop().unwrap();
    let mut objs_c = HashMap::new();
    objs_c.insert(
        ref_p.clone(),
        serde_json::to_string(&prompt_manifest).unwrap(),
    );
    for o in prompt_objs {
        objs_c.insert(
            o.context.raw_ref.clone(),
            serde_json::to_string(&o).unwrap(),
        );
    }
    objs_c.insert(
        ref_a.clone(),
        serde_json::to_string(&asst_manifest).unwrap(),
    );
    // Intentionally drop 1 chunk from `asst_objs`!
    asst_objs.pop();
    for o in asst_objs {
        objs_c.insert(
            o.context.raw_ref.clone(),
            serde_json::to_string(&o).unwrap(),
        );
    }
    let spans_c = json!([{
        "span_id": "sp-mm", "trace_id": "tr-mm", "parent_span_id": null, "name": "turn:1", "kind": 1,
        "start_unix_nano": "1700000005000000000", "end_unix_nano": null, "status": 1,
        "session_id": "sess-mm", "harness": "antigravity", "tool_name": null, "tool_use_id": null, "turn_id": "t1",
        "resource_json": "[{\"key\":\"gently.tenant_id\",\"value\":{\"stringValue\":\"personal\"}},{\"key\":\"gently.device_id\",\"value\":{\"stringValue\":\"capture\"}}]",
        "attrs_json": serde_json::to_string(&json!([
            {"key":"gently.prompt.raw_ref","value":{"stringValue":ref_p}},
            {"key":"gently.assistant.raw_ref","value":{"stringValue":ref_a}}
        ])).unwrap(),
    }]);
    let (url_c, _) = mock_collector(serde_json::to_string(&spans_c).unwrap(), objs_c);
    let run_c = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .env("GENTLY_STATE_DIR", &state_c)
            .env("GENTLY_COLLECTOR_URL", &url_c)
            .env("GENTLY_TOKEN", "synthetic-token")
            .env("GENTLY_CAPTURE_RAW_VALUES", "1")
            .env("GENTLY_RESOLVE_RAW_VALUES", "1")
            .env("GENTLY_RAW_MANIFEST", &manifest_path)
            .env("GENTLY_RAW_TRUST", &trust_path)
            .env("GENTLY_RAW_IDENTITY", &id_path)
            .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
            .output()
            .unwrap()
    };
    let idx_c = run_c(&["semantic", "index", "--json"]);
    assert!(
        idx_c.status.success(),
        "index c stderr: {}",
        String::from_utf8_lossy(&idx_c.stderr)
    );
    let idx_c_json: Value = serde_json::from_slice(&idx_c.stdout).unwrap();
    assert_eq!(idx_c_json["spans_indexed"], 0);
    let st_c_json: Value =
        serde_json::from_slice(&run_c(&["semantic", "status", "--json"]).stdout).unwrap();
    assert_eq!(st_c_json["covered_spans"], 0);

    // Case D: With a global watermark set and >`max_spans` already-covered turns in the 24h
    // lookback window, `--max-spans 2` still scans past covered metadata, indexes the 1 new turn,
    // advances `watermark_newest_iso`, and reports `coverage_complete: true`.
    let state_d = dir.path().join("state-d");
    std::fs::create_dir_all(state_d.join("tenants/personal/devices/local")).unwrap();
    std::fs::set_permissions(&state_d, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut objs_d = HashMap::new();
    let mut spans_d1 = Vec::new();
    for i in (0..4usize).rev() {
        let r = format!("9999999999999999999999999999990{i}");
        let sid = format!("sp-d-{i}");
        let o = gently_raw::seal(
            &verified,
            RawContext {
                tenant_id: "personal".into(),
                device_id: "capture".into(),
                key_epoch: 1,
                raw_ref: r.clone(),
                session_id: format!("sess-d-{i}"),
                harness: "claude-code".into(),
                event: "Stop".into(),
            },
            BTreeMap::from([(
                "gently.prompt".into(),
                format!("already indexed lookback turn number {i}"),
            )]),
            BTreeMap::from([("gently.prompt".into(), vec![sid.clone()])]),
        )
        .unwrap();
        objs_d.insert(r.clone(), serde_json::to_string(&o).unwrap());
        spans_d1.push(json!({
            "span_id": sid,
            "trace_id": format!("tr-d-{i}"),
            "parent_span_id": null,
            "name": "turn:1",
            "kind": 1,
            "start_unix_nano": format!("{}", 1_700_000_100_000_000_000i64 + (i as i64) * 1_000_000_000),
            "end_unix_nano": null,
            "status": 1,
            "session_id": format!("sess-d-{i}"),
            "harness": "claude-code",
            "tool_name": null,
            "tool_use_id": null,
            "turn_id": "t1",
            "resource_json": "[{\"key\":\"gently.tenant_id\",\"value\":{\"stringValue\":\"personal\"}},{\"key\":\"gently.device_id\",\"value\":{\"stringValue\":\"capture\"}}]",
            "attrs_json": serde_json::to_string(&json!([{"key":"gently.prompt.raw_ref","value":{"stringValue":r}}])).unwrap(),
        }));
    }
    let (url_d1, _) = mock_collector(serde_json::to_string(&spans_d1).unwrap(), objs_d.clone());
    let run_d = |url: &str, args: &[&str]| {
        Command::new(bin)
            .args(args)
            .env("GENTLY_STATE_DIR", &state_d)
            .env("GENTLY_COLLECTOR_URL", url)
            .env("GENTLY_TOKEN", "synthetic-token")
            .env("GENTLY_CAPTURE_RAW_VALUES", "1")
            .env("GENTLY_RESOLVE_RAW_VALUES", "1")
            .env("GENTLY_RAW_MANIFEST", &manifest_path)
            .env("GENTLY_RAW_TRUST", &trust_path)
            .env("GENTLY_RAW_IDENTITY", &id_path)
            .env("GENTLY_SEMANTIC_SOCKET", &sock_path)
            .output()
            .unwrap()
    };
    let idx_d = run_d(&url_d1, &["semantic", "index", "--json"]);
    assert!(idx_d.status.success());
    let idx_d_json: Value = serde_json::from_slice(&idx_d.stdout).unwrap();
    let wm_before = idx_d_json["watermark_newest_iso"]
        .as_str()
        .unwrap()
        .to_string();

    let ref_new = "99999999999999999999999999999999".to_string();
    let obj_new = gently_raw::seal(
        &verified,
        RawContext {
            tenant_id: "personal".into(),
            device_id: "capture".into(),
            key_epoch: 1,
            raw_ref: ref_new.clone(),
            session_id: "sess-d-new".into(),
            harness: "claude-code".into(),
            event: "Stop".into(),
        },
        BTreeMap::from([(
            "gently.prompt".into(),
            "watermarkdeltasentinel new post watermark turn".into(),
        )]),
        BTreeMap::from([("gently.prompt".into(), vec!["sp-d-new".into()])]),
    )
    .unwrap();
    objs_d.insert(ref_new.clone(), serde_json::to_string(&obj_new).unwrap());
    let mut spans_d2 = vec![json!({
        "span_id": "sp-d-new",
        "trace_id": "tr-d-new",
        "parent_span_id": null,
        "name": "turn:1",
        "kind": 1,
        "start_unix_nano": "1700000110000000000",
        "end_unix_nano": null,
        "status": 1,
        "session_id": "sess-d-new",
        "harness": "claude-code",
        "tool_name": null,
        "tool_use_id": null,
        "turn_id": "t1",
        "resource_json": "[{\"key\":\"gently.tenant_id\",\"value\":{\"stringValue\":\"personal\"}},{\"key\":\"gently.device_id\",\"value\":{\"stringValue\":\"capture\"}}]",
        "attrs_json": serde_json::to_string(&json!([{"key":"gently.prompt.raw_ref","value":{"stringValue":ref_new}}])).unwrap(),
    })];
    spans_d2.extend(spans_d1);
    let (url_d2, _) = mock_collector(serde_json::to_string(&spans_d2).unwrap(), objs_d);
    let search_d = run_d(
        &url_d2,
        &[
            "search",
            "watermarkdeltasentinel",
            "--semantic",
            "--max-spans",
            "2",
            "--json",
        ],
    );
    assert!(search_d.status.success());
    let search_d_json: Value = serde_json::from_slice(&search_d.stdout).unwrap();
    assert_eq!(search_d_json["coverage_complete"], true);
    assert_eq!(search_d_json["newly_indexed"], 1);
    assert_eq!(search_d_json["matches"][0]["span_id"], "sp-d-new");
    assert_ne!(
        search_d_json["watermark_newest_iso"].as_str().unwrap(),
        wm_before
    );
}
