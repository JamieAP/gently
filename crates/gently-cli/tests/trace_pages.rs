use assert_cmd::Command;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

fn row(id: &str) -> Value {
    json!({"span_id":id,"trace_id":"synthetic","name":"synthetic","kind":1,
        "start_unix_nano":"1","end_unix_nano":"2","status":0,"attrs_json":"[]"})
}
fn page(id: &str, cursor: Option<&str>) -> Value {
    json!({"rows":[row(id)],"next_cursor":cursor,"complete":cursor.is_none()})
}
fn ok(body: Value) -> (&'static str, Value) {
    ("200 OK", body)
}

fn turn_row(id: &str, turn: &str) -> Value {
    let mut row = row(id);
    row["turn_id"] = turn.into();
    row
}
fn turn_page(id: &str, turn: &str, cursor: Option<&str>) -> Value {
    json!({"rows":[turn_row(id, turn)],"next_cursor":cursor,"complete":cursor.is_none()})
}

/// Run `gently trace synthetic --json` against a synthetic collector.
fn trace_with(responses: Vec<(&'static str, Value)>) -> (assert_cmd::assert::Assert, Vec<String>) {
    run_with(&["trace", "synthetic", "--json"], responses)
}

/// Serve one response per request, in order, then stop listening, and run
/// `gently` with `args` against it. Returns the CLI result and each request line.
fn run_with(
    args: &[&str],
    responses: Vec<(&'static str, Value)>,
) -> (assert_cmd::assert::Assert, Vec<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in responses {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() > deadline {
                            return requests;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("synthetic collector: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                headers.push(byte[0]);
                assert!(headers.len() < 16 * 1024);
            }
            requests.push(
                String::from_utf8(headers)
                    .unwrap()
                    .lines()
                    .next()
                    .unwrap()
                    .to_owned(),
            );
            let body = body.to_string();
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        }
        requests
    });
    let home = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("gently")
        .unwrap()
        .env_clear()
        .env("HOME", home.path())
        .args(args)
        .env("GENTLY_COLLECTOR_URL", format!("http://{address}"))
        .env("GENTLY_TOKEN", "synthetic-auth")
        .env("GENTLY_TENANT_ID", "personal")
        .assert();
    (output, server.join().unwrap())
}

fn span_ids(output: assert_cmd::assert::Assert) -> Vec<String> {
    let rows: Vec<Value> = serde_json::from_slice(&output.success().get_output().stdout).unwrap();
    rows.iter()
        .map(|row| row["span_id"].as_str().unwrap().to_owned())
        .collect()
}

fn fails_with(output: assert_cmd::assert::Assert, message: &str) {
    output
        .failure()
        .stdout(predicates::str::is_empty())
        .stderr(predicates::str::contains(message));
}

#[test]
fn assembles_complete_cursor_pages() {
    let (output, requests) = trace_with(vec![
        ok(page("1", Some("next"))),
        ok(page("2", Some("final"))),
        ok(page("3", None)),
    ]);
    assert_eq!(span_ids(output), ["1", "2", "3"]);
    assert!(requests[0].contains("page=1") && !requests[0].contains("cursor="));
    assert!(requests[1].contains("cursor=next"));
    assert!(requests[2].contains("cursor=final"));
}

#[test]
fn rejects_a_repeated_cursor_without_requesting_it_again() {
    let (output, requests) = trace_with(vec![
        ok(page("1", Some("next"))),
        ok(page("2", Some("next"))),
    ]);
    fails_with(output, "invalid or repeated trace cursor");
    assert_eq!(requests.len(), 2);
}

#[test]
fn rejects_inconsistent_completion() {
    for body in [
        json!({"rows":[row("1")],"next_cursor":null,"complete":false}),
        json!({"rows":[row("1")],"next_cursor":"next","complete":true}),
    ] {
        let (output, requests) = trace_with(vec![ok(body)]);
        fails_with(output, "inconsistent trace pagination response");
        assert_eq!(requests.len(), 1);
    }
}

#[test]
fn rejects_rows_from_another_trace() {
    let mut body = page("1", None);
    body["rows"][0]["trace_id"] = "other".into();
    let (output, _) = trace_with(vec![ok(body)]);
    fails_with(output, "collector returned a different trace");
}

#[test]
fn restarts_the_read_when_the_trace_changes() {
    let conflict = (
        "409 Conflict",
        json!({"error":"Trace changed during pagination; repeat the query"}),
    );
    let (output, requests) = trace_with(vec![
        ok(page("1", Some("next"))),
        conflict,
        ok(page("1", Some("again"))),
        ok(page("2", None)),
    ]);
    assert_eq!(span_ids(output), ["1", "2"]);
    assert_eq!(requests.len(), 4);
    assert!(!requests[2].contains("cursor="));
}

#[test]
fn gives_up_after_three_reads_that_each_see_a_change() {
    // A span repeated across pages is the same change, detected by the CLI.
    let attempt = || [ok(page("1", Some("next"))), ok(page("1", None))];
    let (output, requests) = trace_with(
        attempt()
            .into_iter()
            .chain(attempt())
            .chain(attempt())
            .collect(),
    );
    fails_with(output, "trace changed during pagination on 3 attempts");
    assert_eq!(requests.len(), 6);
}

#[test]
fn reports_the_collectors_reason_for_a_rejected_page() {
    let (output, _) = trace_with(vec![(
        "413 Payload Too Large",
        json!({"error":"A trace row exceeds the bounded page budget"}),
    )]);
    fails_with(
        output,
        "collector query returned HTTP 413: A trace row exceeds the bounded page budget",
    );
}

#[cfg(unix)]
#[test]
fn old_watcher_parameter_rejection_retries_legacy_once_without_retrying_other_failures() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    for error in [
        "unsupported query parameter",
        "query tenant differs from watcher tenant",
    ] {
        let home = tempfile::Builder::new()
            .prefix("gp-")
            .tempdir_in("/tmp")
            .unwrap();
        let runtime = home
            .path()
            .join(".gently/tenants/personal/devices/synthetic");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = runtime.join("query.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let fallback = error == "unsupported query parameter";
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for index in 0..if fallback { 2 } else { 1 } {
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("synthetic broker: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = String::new();
                BufReader::new(&mut stream).read_line(&mut request).unwrap();
                requests.push(serde_json::from_str::<Value>(&request).unwrap());
                let response = if index == 0 {
                    json!({"error":error})
                } else {
                    json!({"result":[row("legacy")]})
                };
                writeln!(stream, "{response}").unwrap();
            }
            requests
        });
        let output = Command::cargo_bin("gently")
            .unwrap()
            .env_clear()
            .env("HOME", home.path())
            .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:8787")
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "synthetic")
            .args(["trace", "synthetic", "--json"])
            .assert();
        if fallback {
            output.success().stdout(predicates::str::contains("legacy"));
        } else {
            output.failure().stderr(predicates::str::contains(error));
        }
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), if fallback { 2 } else { 1 });
        assert!(requests[0]["params"]
            .as_array()
            .unwrap()
            .iter()
            .any(|param| param[0] == "page"));
        if fallback {
            assert!(requests[1]["params"]
                .as_array()
                .unwrap()
                .iter()
                .all(|param| param[0] != "page"));
        }
    }
}

#[test]
fn turn_scoped_read_sends_turn_id_and_never_a_limit() {
    let (output, requests) = run_with(
        &["trace", "synthetic", "--turn", "t1", "--json"],
        vec![ok(turn_page("1", "t1", None))],
    );
    assert_eq!(span_ids(output), ["1"]);
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].contains("op=trace&trace_id=synthetic&page=1&turn_id=t1"),
        "{}",
        requests[0]
    );
    assert!(!requests[0].contains("limit="));
}

#[test]
fn turn_scoped_read_rejects_rows_the_collector_did_not_scope() {
    let (output, requests) = run_with(
        &["trace", "synthetic", "--turn", "t1", "--json"],
        vec![ok(page("1", None))],
    );
    fails_with(output, "predates turn-scoped reads");
    assert_eq!(requests.len(), 1);
}

#[test]
fn single_page_read_sends_cursor_and_limit_and_prints_the_envelope() {
    let (output, requests) = run_with(
        &[
            "trace",
            "synthetic",
            "--json",
            "--cursor",
            "c1",
            "--page-limit",
            "5",
        ],
        vec![ok(page("1", Some("c2")))],
    );
    let envelope: Value = serde_json::from_slice(&output.success().get_output().stdout).unwrap();
    assert_eq!(envelope["rows"].as_array().unwrap().len(), 1);
    assert_eq!(envelope["next_cursor"], "c2");
    assert_eq!(envelope["complete"], false);
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].contains("page=1&cursor=c1&limit=5"),
        "{}",
        requests[0]
    );
}

#[test]
fn single_page_read_does_not_retry_on_trace_changed() {
    let (output, requests) = run_with(
        &["trace", "synthetic", "--json", "--page-limit", "5"],
        vec![(
            "409 Conflict",
            json!({"error":"Trace changed during pagination; repeat the query"}),
        )],
    );
    output.failure();
    assert_eq!(requests.len(), 1);
}

#[test]
fn raw_flag_without_permission_fails_before_querying() {
    let (output, requests) = run_with(&["trace", "synthetic", "--json", "--raw"], vec![]);
    fails_with(output, "not enabled for raw resolution");
    assert!(requests.is_empty());
}

#[test]
fn ordinal_turn_selector_resolves_through_the_turns_op() {
    let (output, requests) = run_with(
        &["trace", "synthetic", "--turn", "2", "--json"],
        vec![
            ok(json!([
                {"turn_id":"a","ordinal":1,"span_count":1},
                {"turn_id":"b","ordinal":2,"span_count":1}
            ])),
            ok(turn_page("1", "b", None)),
        ],
    );
    assert_eq!(span_ids(output), ["1"]);
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0].starts_with("GET /v1/query?tenant_id=personal&op=turns&trace_id=synthetic"),
        "{}",
        requests[0]
    );
    assert!(requests[1].contains("turn_id=b"), "{}", requests[1]);
}

#[test]
fn turns_command_lists_turns_as_a_table_and_json() {
    let turns = json!([{"turn_id":"abc","ordinal":1,"start":"1000000","end":"2000000",
        "span_count":3,"tool_count":1,"error_count":0}]);
    let (output, _) = run_with(&["turns", "synthetic"], vec![ok(turns.clone())]);
    output
        .success()
        .stdout(predicates::str::contains("ordinal"))
        .stdout(predicates::str::contains("turn_id"))
        .stdout(predicates::str::contains("abc"));
    let (output, requests) = run_with(
        &[
            "turns",
            "synthetic",
            "--json",
            "--limit",
            "5",
            "--order",
            "start_asc",
        ],
        vec![ok(turns)],
    );
    output.success();
    assert!(
        requests[0].contains("op=turns&trace_id=synthetic&limit=5&order=start_asc "),
        "{}",
        requests[0]
    );
}

#[test]
fn stats_scoped_to_a_trace_and_turn() {
    let (output, requests) = run_with(
        &[
            "stats",
            "--trace-id",
            "synthetic",
            "--turn-id",
            "t1",
            "--json",
        ],
        vec![ok(json!([]))],
    );
    output.success();
    assert!(
        requests[0].contains("op=stats&trace_id=synthetic&turn_id=t1 "),
        "{}",
        requests[0]
    );
}

#[test]
fn spans_filtered_by_turn_id() {
    let (output, requests) = run_with(&["spans", "--turn-id", "t1", "--json"], vec![ok(json!([]))]);
    output.success();
    assert!(
        requests[0].contains("op=spans&turn_id=t1 "),
        "{}",
        requests[0]
    );
}

#[cfg(unix)]
#[test]
fn old_watcher_rejection_of_a_turn_scoped_read_is_not_retried_as_a_legacy_read() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    let home = tempfile::Builder::new()
        .prefix("gp-")
        .tempdir_in("/tmp")
        .unwrap();
    let runtime = home
        .path()
        .join(".gently/tenants/personal/devices/synthetic");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = runtime.join("query.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("synthetic broker: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = String::new();
        BufReader::new(&mut stream).read_line(&mut request).unwrap();
        requests.push(serde_json::from_str::<Value>(&request).unwrap());
        writeln!(stream, "{}", json!({"error":"unsupported query parameter"})).unwrap();
        requests
    });
    Command::cargo_bin("gently")
        .unwrap()
        .env_clear()
        .env("HOME", home.path())
        .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:8787")
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "synthetic")
        .args(["trace", "synthetic", "--turn", "t1", "--json"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("restart gently export --watch"));
    assert_eq!(server.join().unwrap().len(), 1, "no legacy retry");
}

#[test]
fn usage_against_a_collector_that_predates_it_names_the_upgrade() {
    let (output, requests) = run_with(
        &["usage", "--json", "--by", "model,day", "--agent", "main"],
        vec![("404 Not Found", json!({"error":"Not found"}))],
    );
    output
        .failure()
        .stderr(predicates::str::contains("predates token usage rollups"));
    assert!(requests[0].contains("op=usage"), "{requests:?}");
    assert!(requests[0].contains("group_by=model%2Cday"), "{requests:?}");
    assert!(requests[0].contains("agent=main"), "{requests:?}");
}

#[test]
fn usage_with_prices_leaves_a_group_with_an_unpriced_model_unpriced() {
    let metrics = |calls: u64, input: u64| {
        json!({"calls":calls,"reported_calls":calls,"error_calls":0,"input_tokens":input,
            "cache_read_tokens":0,"cache_write_tokens":0,"cache_write_5m_tokens":0,
            "cache_write_1h_tokens":0,"output_tokens":10,"reasoning_tokens":0,
            "prompt_tokens":input,"prompt_tokens_max":input,"calls_over_100k":0,
            "calls_over_200k":0,"calls_over_500k":0,"first":"1","last":"2"})
    };
    let group = |harness: &str, model: &str, calls: u64, input: u64| {
        let mut group = metrics(calls, input);
        group["harness"] = harness.into();
        group["model"] = model.into();
        group
    };
    let report = json!({"group_by":["harness","model"],"recorded":true,"truncated":false,
        "totals":metrics(6, 600),
        "groups":[group("claude-code","priced-model",2,200), group("claude-code","bare-model",1,100),
                  group("codex","priced-model",3,300)]});
    let home = tempfile::tempdir().unwrap();
    let prices = home.path().join("prices.json");
    std::fs::write(
        &prices,
        r#"{"usd_per_million_tokens":{"priced-model":
        {"input":1,"cache_read":1,"cache_write_5m":1,"cache_write_1h":1,"output":1}}}"#,
    )
    .unwrap();
    let (output, _) = run_with(
        &[
            "usage",
            "--json",
            "--by",
            "harness",
            "--order",
            "cost",
            "--prices",
            prices.to_str().unwrap(),
        ],
        vec![ok(report)],
    );
    let out: Value = serde_json::from_slice(&output.success().get_output().stdout).unwrap();
    let groups = out["groups"].as_array().unwrap();
    let harnesses: Vec<_> = groups.iter().map(|g| g["harness"].clone()).collect();
    assert_eq!(
        harnesses,
        [json!("codex"), json!("claude-code")],
        "the unpriced group sorts last"
    );
    assert!(groups[0]["estimated_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(
        (&groups[0]["unpriced_calls"], &groups[0]["unpriced_tokens"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(groups[1]["estimated_usd"], Value::Null);
    assert_eq!(
        (&groups[1]["unpriced_calls"], &groups[1]["unpriced_tokens"]),
        (&json!(1), &json!(110))
    );
    assert_eq!(out["totals"]["estimated_usd"], Value::Null);
    assert_eq!(out["pricing"]["unpriced_models"], json!(["bare-model"]));
    // This device does not read Claude transcripts, so the report says how
    // to turn that on rather than letting missing usage read as none.
    assert_eq!(out["usage_capture"], "off");
    assert!(out["usage_capture_note"]
        .as_str()
        .unwrap()
        .contains("capture_usage = true"));
}

#[test]
fn usage_validates_dimensions_and_cost_order_before_any_request() {
    for args in [
        &["usage", "--by", "price"][..],
        &["usage", "--order", "cost"][..],
        &["usage", "--order", "sideways"][..],
        &["usage", "--by", "model,day,week,cwd,harness"][..],
    ] {
        let (output, requests) = run_with(args, vec![]);
        output.failure();
        assert!(requests.is_empty(), "{args:?} reached the collector");
    }
}

#[test]
fn traces_and_turns_from_a_collector_without_usage_still_read() {
    let trace = json!([{"trace_id":"t","session_id":"s","harness":"codex","start":"1",
        "last_activity":"2","span_count":1,"error_count":0,"turn_count":1}]);
    let (output, _) = run_with(&["traces", "--json"], vec![ok(trace)]);
    let rows: Value = serde_json::from_slice(&output.success().get_output().stdout).unwrap();
    assert_eq!(rows[0]["usage"], Value::Null);
    let usage = json!({"calls":2,"input_tokens":1,"cache_read_tokens":2,"cache_write_tokens":3,
        "output_tokens":4,"reasoning_tokens":1,"prompt_tokens_max":5});
    let turns = json!([{"turn_id":"u","span_count":1,"usage":usage}]);
    let (output, _) = run_with(&["turns", "t", "--json"], vec![ok(turns)]);
    let rows: Value = serde_json::from_slice(&output.success().get_output().stdout).unwrap();
    assert_eq!(rows[0]["usage"], usage);
}

#[test]
fn usage_through_a_watcher_that_predates_it_names_the_upgrade() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    let home = tempfile::Builder::new()
        .prefix("gp-")
        .tempdir_in("/tmp")
        .unwrap();
    let runtime = home
        .path()
        .join(".gently/tenants/personal/devices/synthetic");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = runtime.join("query.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(&mut stream).read_line(&mut request).unwrap();
        // What a watcher built before op=usage answers.
        writeln!(
            stream,
            "{}",
            json!({"error":"query operation is not read-only"})
        )
        .unwrap();
    });
    Command::cargo_bin("gently")
        .unwrap()
        .env_clear()
        .env("HOME", home.path())
        .env("GENTLY_COLLECTOR_URL", "http://127.0.0.1:8787")
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "synthetic")
        .args(["usage"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("predates token usage rollups"));
    server.join().unwrap();
}
