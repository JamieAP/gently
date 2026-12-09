//! Desktop query delegation uses a private socket, never a token handoff.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Watcher(Child);
impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(state: &std::path::Path, url: &str) -> Watcher {
    Watcher(
        Command::new(assert_cmd::cargo::cargo_bin!("gently"))
            .args(["export", "--watch", "--serve-queries"])
            .env("GENTLY_STATE_DIR", state)
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env("GENTLY_TOKEN", "synthetic-broker-token")
            .env_remove("GENTLY_READ_TOKEN")
            .env("GENTLY_COLLECTOR_URL", url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn wait_ready(watcher: &mut Watcher, path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o777 == 0o600)
        || UnixStream::connect(path).is_err()
    {
        assert!(
            watcher.0.try_wait().unwrap().is_none(),
            "watcher exited before creating query socket"
        );
        assert!(Instant::now() < deadline, "query socket never became ready");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn request(path: &std::path::Path, req: serde_json::Value) -> serde_json::Value {
    let mut stream = UnixStream::connect(path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    if let Err(error) = writeln!(stream, "{req}") {
        // A bounded receiver can reject an oversized request and close before
        // the sender finishes writing. macOS can report NotConnected instead
        // of BrokenPipe; the bounded error response must still be readable.
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::NotConnected
        ));
    }
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn broker_reports_busy_and_recovers_after_slots_are_released() {
    let dir = tempfile::tempdir_in(if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/private/tmp")
    } else {
        std::env::temp_dir()
    })
    .unwrap();
    let mut watcher = start(dir.path(), "http://127.0.0.1:9");
    let socket = dir
        .path()
        .join("tenants/personal/devices/capture-host/query.sock");
    wait_ready(&mut watcher, &socket);
    std::thread::sleep(Duration::from_millis(50));
    let holders: Vec<_> = (0..16)
        .map(|_| UnixStream::connect(&socket).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(50));
    let req = serde_json::json!({
        "collector_url":"http://127.0.0.1:9", "tenant_id":"personal", "params":[["op","write"]]
    });
    assert_eq!(request(&socket, req.clone())["error"], "query broker busy");
    drop(holders);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let response = request(&socket, req.clone());
        if response["error"] == "query operation is not read-only" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "broker did not release completed slots"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(watcher.0.try_wait().unwrap().is_none());
}

#[test]
fn tokenless_cli_and_mcp_query_through_unlocked_watcher() {
    let dir = tempfile::tempdir_in(if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/private/tmp")
    } else {
        std::env::temp_dir()
    })
    .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let collector = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut headers = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                headers.push_str(&line);
            }
            assert!(headers.starts_with("GET /v1/query?tenant_id=personal&op=traces"));
            assert!(headers
                .to_lowercase()
                .contains("authorization: bearer synthetic-broker-token"));
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]").unwrap();
        }
    });
    let mut watcher = start(dir.path(), &url);
    let socket = dir
        .path()
        .join("tenants/personal/devices/capture-host/query.sock");
    wait_ready(&mut watcher, &socket);
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_cmd::Command::cargo_bin("gently")
        .unwrap()
        .args(["traces", "--json"])
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_COLLECTOR_URL", &url)
        .assert()
        .success()
        .stdout("[]\n");
    let output = assert_cmd::Command::cargo_bin("gently").unwrap().arg("mcp")
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_TENANT_ID", "personal").env("GENTLY_DEVICE_ID", "capture-host").env_remove("GENTLY_TOKEN")
        .env("GENTLY_COLLECTOR_URL", &url)
        .write_stdin(concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"synthetic\",\"version\":\"1\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"list_traces\",\"arguments\":{}}}\n"
        ))
        .assert().success().get_output().stdout.clone();
    let response: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output).lines().last().unwrap()).unwrap();
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert_eq!(response["result"]["content"][0]["text"], "[]");
    assert!(!String::from_utf8(output)
        .unwrap()
        .contains("synthetic-broker-token"));
    collector.join().unwrap();
    let invalid = request(
        &socket,
        serde_json::json!({"tenant_id":"personal","collector_url":url,"params":[["op","delete"]]}),
    );
    assert!(invalid["error"].is_string());
    let wrong_target = request(
        &socket,
        serde_json::json!({"tenant_id":"personal","collector_url":"http://other.invalid","params":[["op","traces"]]}),
    );
    assert!(wrong_target["error"].is_string());
    let wrong_tenant = request(
        &socket,
        serde_json::json!({"tenant_id":"other","collector_url":url,"params":[["op","traces"]]}),
    );
    assert_eq!(
        wrong_tenant["error"],
        "query tenant differs from watcher tenant"
    );
    let tenant_override = request(
        &socket,
        serde_json::json!({"tenant_id":"personal","collector_url":url,"params":[["op","traces"],["tenant_id","other"]]}),
    );
    assert_eq!(tenant_override["error"], "unsupported query parameter");
    // Watcher's graceful shutdown removes the socket.
    Command::new("kill")
        .args(["-INT", &watcher.0.id().to_string()])
        .status()
        .unwrap();
    assert!(watcher.0.wait().unwrap().success());
    assert!(!socket.exists());
}

#[test]
fn tokenless_turn_listing_relays_through_the_unlocked_watcher() {
    let dir = tempfile::tempdir_in(if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/private/tmp")
    } else {
        std::env::temp_dir()
    })
    .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let collector = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request_line = String::new();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        reader.read_line(&mut request_line).unwrap();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        assert!(
            request_line.starts_with("GET /v1/query?tenant_id=personal&op=turns&trace_id=t "),
            "{request_line}"
        );
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]").unwrap();
    });
    let mut watcher = start(dir.path(), &url);
    let socket = dir
        .path()
        .join("tenants/personal/devices/capture-host/query.sock");
    wait_ready(&mut watcher, &socket);
    assert_cmd::Command::cargo_bin("gently")
        .unwrap()
        .args(["turns", "t", "--json"])
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_COLLECTOR_URL", &url)
        .assert()
        .success()
        .stdout("[]\n");
    collector.join().unwrap();
}

#[test]
fn query_socket_never_replaces_a_symlink_or_regular_file() {
    for symlink in [false, true] {
        let dir = tempfile::tempdir_in(if cfg!(target_os = "macos") {
            std::path::PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        })
        .unwrap();
        let target = dir.path().join("keep");
        std::fs::write(&target, "unrelated data").unwrap();
        let socket = dir
            .path()
            .join("tenants/personal/devices/capture-host/query.sock");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        if symlink {
            std::os::unix::fs::symlink(&target, &socket).unwrap();
        } else {
            std::fs::write(&socket, "unrelated data").unwrap();
        }
        let mut watcher = start(dir.path(), "http://127.0.0.1:9");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = watcher.0.try_wait().unwrap() {
                assert!(!status.success());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watcher accepted a non-socket path"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut data = String::new();
        std::fs::File::open(&target)
            .unwrap()
            .read_to_string(&mut data)
            .unwrap();
        assert_eq!(data, "unrelated data");
        assert!(socket.exists());
    }
}

#[test]
fn stale_socket_recovers_and_invalid_queries_do_not_disable_the_broker() {
    use std::os::unix::net::UnixListener;
    let dir = tempfile::tempdir_in(if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/private/tmp")
    } else {
        std::env::temp_dir()
    })
    .unwrap();
    let path = dir
        .path()
        .join("tenants/personal/devices/capture-host/query.sock");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let stale = UnixListener::bind(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    drop(stale);
    let url = "http://127.0.0.1:9";
    let mut watcher = start(dir.path(), url);
    wait_ready(&mut watcher, &path);
    for params in [
        serde_json::json!([["op", "traces"], ["op", "stats"]]),
        serde_json::json!([["op", "stats"], ["url", "http://other.invalid"]]),
        serde_json::json!([["op", "traces"], ["name", "x".repeat(70_000)]]),
    ] {
        let result = request(
            &path,
            serde_json::json!({"tenant_id":"personal","collector_url":url,"params":params}),
        );
        assert!(result["error"].is_string());
        assert!(!result.to_string().contains("synthetic-broker-token"));
    }
    let result = request(
        &path,
        serde_json::json!({"tenant_id":"personal","collector_url":url,"params":[["op","stats"]]}),
    );
    assert_eq!(result["error"], "collector query transport failed");
    assert!(watcher.0.try_wait().unwrap().is_none());
}

#[test]
fn queued_history_survives_authentication_failure_with_or_without_the_compat_flag() {
    for (flag, expected) in [(None, 3), (Some("--preserve-backlog"), 3)] {
        let dir = tempfile::tempdir_in(if cfg!(target_os = "macos") {
            std::path::PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        })
        .unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "outbox_cap = 1\nprefer_quic = false\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("tenants/personal/devices/capture-host")).unwrap();
        let store = gently_store::Store::open(
            &dir.path()
                .join("tenants/personal/devices/capture-host/state.db"),
        )
        .unwrap();
        for _ in 0..3 {
            store.outbox_enqueue("{\"resourceSpans\":[]}").unwrap();
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let collector = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut input = [0; 4096];
            assert!(stream.read(&mut input).unwrap() > 0);
            stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        });
        let mut cmd = assert_cmd::Command::cargo_bin("gently").unwrap();
        cmd.arg("export");
        if let Some(flag) = flag {
            cmd.arg(flag);
        }
        cmd.env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env("GENTLY_TOKEN", "synthetic-broker-token")
            .env("GENTLY_COLLECTOR_URL", url)
            .assert()
            .failure()
            .stderr(predicates::str::contains("401"));
        collector.join().unwrap();
        assert_eq!(store.outbox_len().unwrap(), expected);
    }
}

#[test]
fn malformed_collector_fields_never_reach_tokenless_cli_diagnostics() {
    let dir = tempfile::tempdir_in(if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/private/tmp")
    } else {
        std::env::temp_dir()
    })
    .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let collector = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let body = r#"[{"span_count":"synthetic-private-decode-canary"}]"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let mut watcher = start(dir.path(), &url);
    let socket = dir
        .path()
        .join("tenants/personal/devices/capture-host/query.sock");
    wait_ready(&mut watcher, &socket);
    let output = assert_cmd::Command::cargo_bin("gently")
        .unwrap()
        .args(["traces", "--json"])
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env("GENTLY_COLLECTOR_URL", &url)
        .env_remove("GENTLY_TOKEN")
        .assert()
        .failure()
        .get_output()
        .clone();
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid local query response"));
    for bytes in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(bytes).contains("synthetic-private-decode-canary"));
    }
    collector.join().unwrap();
}

#[test]
fn ephemeral_broker_fts_index_stays_in_memory_and_vanishes_on_restart() {
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let dir = tempfile::tempdir_in(if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/private/tmp")
    } else {
        std::env::temp_dir()
    })
    .unwrap();
    let socket = dir
        .path()
        .join("tenants/personal/devices/capture-host/query.sock");

    // Create a real age identity + sealed RawObject for the mock collector.
    let (recipient, identity_secret) = gently_raw::generate_identity();
    let identity_bytes = age::secrecy::ExposeSecret::expose_secret(&identity_secret).as_bytes();
    let raw_ref = "0123456789abcdef0123456789abcdef";
    let trace_id = "11111111111111111111111111111111";
    let span_id = "1111111111111001";
    let owner_key = gently_raw::OwnerKey::generate();
    let signed = gently_raw::sign_manifest(
        gently_raw::Manifest {
            version: 1,
            tenant_id: "personal".into(),
            key_epoch: 1,
            expires_unix_secs: 4_102_444_800,
            readers: vec![gently_raw::Recipient {
                device_id: "reader".into(),
                key_id: "reader-1".into(),
                recipient,
            }],
        },
        &owner_key,
    )
    .unwrap();
    let trusted = gently_raw::VerifiedManifest::verify(
        &signed,
        &gently_raw::TrustPin {
            tenant_id: "personal".into(),
            owner_verify_key_b64: owner_key.verification_key_b64(),
            min_epoch: 1,
            manifest_digest: gently_raw::manifest_digest(&signed.manifest).unwrap(),
        },
    )
    .unwrap();
    let mut fields = std::collections::BTreeMap::new();
    fields.insert(
        "gently.tool_response".to_string(),
        "found synthetic-ephemeral-needle in RAM only".to_string(),
    );
    let mut targets = std::collections::BTreeMap::new();
    targets.insert(
        "gently.tool_response".to_string(),
        vec![span_id.to_string()],
    );
    let sealed = gently_raw::seal(
        &trusted,
        gently_raw::RawContext {
            tenant_id: "personal".into(),
            device_id: "capture-host".into(),
            key_epoch: 1,
            raw_ref: raw_ref.into(),
            session_id: "sess-ephemeral".into(),
            harness: "antigravity".into(),
            event: "PostToolUse".into(),
        },
        fields,
        targets,
    )
    .unwrap();
    let sealed_json = serde_json::to_string(&sealed).unwrap();
    let traces_json = serde_json::json!([{
        "trace_id": trace_id,
        "session_id": "sess-ephemeral",
        "harness": "antigravity",
        "cwd": "/workspace/gently",
        "start": "1700000100000000000",
        "last_activity": "1700000101000000000",
        "span_count": 1,
        "error_count": 0
    }])
    .to_string();
    let trace_page_json = serde_json::json!({
        "rows": [{
            "span_id": span_id,
            "trace_id": trace_id,
            "parent_span_id": null,
            "name": "tool:run_command",
            "kind": 1,
            "start_unix_nano": "1700000100000000000",
            "end_unix_nano": "1700000101000000000",
            "status": 1,
            "session_id": "sess-ephemeral",
            "harness": "antigravity",
            "tool_name": "run_command",
            "tool_use_id": null,
            "turn_id": "turn-1",
            "resource_json": r#"[{"key":"gently.cwd","value":{"stringValue":"/workspace/gently"}},{"key":"gently.device_id","value":{"stringValue":"capture-host"}},{"key":"gently.tenant_id","value":{"stringValue":"personal"}}]"#,
            "attrs_json": serde_json::json!([
                {"key": "gently.event", "value": {"stringValue": "PostToolUse"}},
                {"key": "gently.tool_response.raw_ref", "value": {"stringValue": raw_ref}},
                {"key": "gently.tool_response.bytes", "value": {"stringValue": "44"}}
            ]).to_string()
        }],
        "next_cursor": null,
        "complete": true
    })
    .to_string();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let collector = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut req_line = String::new();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    if reader.read_line(&mut req_line).is_err() {
                        continue;
                    }
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let body = if req_line.contains("/v1/raw-values/") {
                        &sealed_json
                    } else if req_line.contains("op=traces") {
                        &traces_json
                    } else if req_line.contains("op=trace") {
                        &trace_page_json
                    } else {
                        "[]"
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    // 1. Watcher WITHOUT raw identity fails closed on fts_index and fts_search.
    {
        let mut locked = start(dir.path(), &url);
        wait_ready(&mut locked, &socket);
        let status = request(
            &socket,
            serde_json::json!({"tenant_id":"personal","collector_url":url,"params":[["op","fts_status"]]}),
        );
        assert_eq!(status["result"]["exists"], false);
        assert_eq!(status["result"]["ephemeral"], true);
        assert_eq!(status["result"]["raw_reader_unlocked"], false);
        let idx_err = request(
            &socket,
            serde_json::json!({"tenant_id":"personal","collector_url":url,"params":[["op","fts_index"]]}),
        );
        assert_eq!(idx_err["error"], "raw reader is unavailable");
        let search_err = request(
            &socket,
            serde_json::json!({"tenant_id":"personal","collector_url":url,"params":[["op","fts_search"],["query","needle"]]}),
        );
        assert_eq!(search_err["error"], "raw reader is unavailable");
        Command::new("kill")
            .args(["-INT", &locked.0.id().to_string()])
            .status()
            .unwrap();
        assert!(locked.0.wait().unwrap().success());
    }

    let spawn_with_identity = |state: &std::path::Path, collector_url: &str| -> Watcher {
        static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);
        unsafe {
            assert_eq!(libc::fcntl(read_fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            assert_eq!(libc::fcntl(write_fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        }
        let child_fd = 197;
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("gently"));
        cmd.args([
            "export",
            "--watch",
            "--serve-queries",
            "--identity-fd",
            "197",
        ])
        .env("GENTLY_STATE_DIR", state)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env("GENTLY_TOKEN", "synthetic-broker-token")
        .env_remove("GENTLY_READ_TOKEN")
        .env("GENTLY_COLLECTOR_URL", collector_url)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                libc::close(write_fd);
                if libc::dup2(read_fd, child_fd) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if read_fd != child_fd {
                    libc::close(read_fd);
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        unsafe {
            libc::close(read_fd);
        }
        let mut writer = unsafe { std::fs::File::from_raw_fd(write_fd) };
        writer.write_all(identity_bytes).unwrap();
        writer.write_all(b"\n").unwrap();
        drop(writer);
        Watcher(child)
    };

    // 2. Unlocked watcher builds ephemeral RAM index, writes ZERO disk files,
    //    gates CLI search on resolve_raw_values, and wipes on clear or restart.
    {
        let mut unlocked = spawn_with_identity(dir.path(), &url);
        wait_ready(&mut unlocked, &socket);

        // CLI without resolve_raw_values = true fails closed on index AND live cwd search.
        assert_cmd::Command::cargo_bin("gently")
            .unwrap()
            .args(["index", "--json"])
            .env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env_remove("GENTLY_TOKEN")
            .env("GENTLY_COLLECTOR_URL", &url)
            .assert()
            .failure();
        assert_cmd::Command::cargo_bin("gently")
            .unwrap()
            .args([
                "search",
                "needle",
                "--live",
                "--cwd",
                "nonexistent",
                "--json",
            ])
            .env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env_remove("GENTLY_TOKEN")
            .env("GENTLY_COLLECTOR_URL", &url)
            .assert()
            .failure();

        // Duplicate or invalid broker FTS parameters are rejected.
        for bad_params in [
            serde_json::json!([["op", "fts_search"], ["query", "a"], ["query", "b"]]),
            serde_json::json!([["op", "fts_search"], ["query", "a"], ["limit", "abc"]]),
            serde_json::json!([["op", "fts_index"], ["rebuild", "maybe"]]),
            serde_json::json!([["op", "fts_index"], ["limit", "notanumber"]]),
        ] {
            let err = request(
                &socket,
                serde_json::json!({"tenant_id":"personal","collector_url":url,"params":bad_params}),
            );
            assert_eq!(err["error"], "unsupported query parameter");
        }

        // Enable resolve_raw_values in config.toml.
        std::fs::write(
            dir.path().join("config.toml"),
            "resolve_raw_values = true\n",
        )
        .unwrap();

        let idx_out = assert_cmd::Command::cargo_bin("gently")
            .unwrap()
            .args(["index", "--json"])
            .env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env_remove("GENTLY_TOKEN")
            .env("GENTLY_COLLECTOR_URL", &url)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let idx_val: serde_json::Value = serde_json::from_slice(&idx_out).unwrap();
        assert_eq!(idx_val["ephemeral"], true);
        assert_eq!(idx_val["storage"], "broker_memory_only");
        assert_eq!(idx_val["spans_indexed"], 1);
        assert_eq!(idx_val["traces_indexed"], 1);

        // Zero plaintext search.db* files on disk anywhere under state_dir.
        assert!(!dir.path().join("search.db").exists());
        assert!(!dir.path().join("search.db-wal").exists());
        assert!(!dir.path().join("search.db-shm").exists());

        // Fast broker RAM FTS5 search succeeds.
        let search_out = assert_cmd::Command::cargo_bin("gently")
            .unwrap()
            .args(["search", "synthetic-ephemeral-needle", "--json"])
            .env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env_remove("GENTLY_TOKEN")
            .env("GENTLY_COLLECTOR_URL", &url)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let search_val: serde_json::Value = serde_json::from_slice(&search_out).unwrap();
        assert_eq!(search_val["source"], "broker_fts_memory");
        assert_eq!(search_val["ephemeral"], true);
        assert_eq!(search_val["match_count"], 1);
        assert!(search_val["matches"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("synthetic-ephemeral-needle"));

        // Clear wipes RAM index immediately.
        assert_cmd::Command::cargo_bin("gently")
            .unwrap()
            .args(["index", "--clear", "--json"])
            .env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env_remove("GENTLY_TOKEN")
            .env("GENTLY_COLLECTOR_URL", &url)
            .assert()
            .success();
        let cleared_status = request(
            &socket,
            serde_json::json!({"tenant_id":"personal","collector_url":url,"params":[["op","fts_status"]]}),
        );
        assert_eq!(cleared_status["result"]["exists"], false);
        assert_eq!(cleared_status["result"]["spans"], 0);

        // Re-index, then stop the watcher -> index vanishes completely on restart.
        assert_cmd::Command::cargo_bin("gently")
            .unwrap()
            .args(["index", "--json"])
            .env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env_remove("GENTLY_TOKEN")
            .env("GENTLY_COLLECTOR_URL", &url)
            .assert()
            .success();
        Command::new("kill")
            .args(["-INT", &unlocked.0.id().to_string()])
            .status()
            .unwrap();
        assert!(unlocked.0.wait().unwrap().success());
    }

    // 3. After restart, RAM index is empty (lifetime bound strictly to unlocked broker).
    {
        let mut restarted = spawn_with_identity(dir.path(), &url);
        wait_ready(&mut restarted, &socket);
        let status = request(
            &socket,
            serde_json::json!({"tenant_id":"personal","collector_url":url,"params":[["op","fts_status"]]}),
        );
        assert_eq!(status["result"]["exists"], false);
        assert_eq!(status["result"]["spans"], 0);
        Command::new("kill")
            .args(["-INT", &restarted.0.id().to_string()])
            .status()
            .unwrap();
        assert!(restarted.0.wait().unwrap().success());
    }

    stop.store(true, Ordering::Relaxed);
    collector.join().unwrap();
}
