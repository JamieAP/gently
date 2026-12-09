//! Synthetic integration coverage for the silent hook and ciphertext boundary.

use assert_cmd::Command;
use gently_raw::{DeviceIdentity, Manifest, OwnerKey, ReaderIdentities, Recipient, TrustPin};
use gently_store::Store;
use std::path::{Path, PathBuf};

fn runtime(state: &Path) -> PathBuf {
    state.join("tenants/personal/devices/capture-host")
}

fn run_hook(state_dir: &Path, payload: &str) {
    run_hook_capture(state_dir, payload, false);
}

fn run_hook_capture(state_dir: &Path, payload: &str, capture: bool) {
    Command::cargo_bin("gently")
        .unwrap()
        .arg("hook")
        .env("GENTLY_STATE_DIR", state_dir)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_COLLECTOR_URL")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_CAPTURE_RAW_VALUES", if capture { "1" } else { "0" })
        .env("GENTLY_RAW_MANIFEST", state_dir.join("manifest.json"))
        .env("GENTLY_RAW_TRUST", state_dir.join("trust.json"))
        .env_remove("GENTLY_RAW_IDENTITY")
        .write_stdin(payload)
        .assert()
        .success()
        .stdout(predicates::str::is_empty());
}

fn run_strict_capture(state_dir: &Path, payload: &str) -> assert_cmd::assert::Assert {
    Command::cargo_bin("gently")
        .unwrap()
        .arg("capture")
        .arg("--harness")
        .arg("codex")
        .env("GENTLY_STATE_DIR", state_dir)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_COLLECTOR_URL")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_CAPTURE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", state_dir.join("manifest.json"))
        .env("GENTLY_RAW_TRUST", state_dir.join("trust.json"))
        .env_remove("GENTLY_RAW_IDENTITY")
        .write_stdin(payload)
        .assert()
}

fn run_strict_capture_json(state_dir: &Path, payload: &str) -> assert_cmd::assert::Assert {
    Command::cargo_bin("gently")
        .unwrap()
        .arg("capture")
        .arg("--harness")
        .arg("codex")
        .arg("--json")
        .env("GENTLY_STATE_DIR", state_dir)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_COLLECTOR_URL")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_CAPTURE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", state_dir.join("manifest.json"))
        .env("GENTLY_RAW_TRUST", state_dir.join("trust.json"))
        .env_remove("GENTLY_RAW_IDENTITY")
        .write_stdin(payload)
        .assert()
}

fn enrollment(state: &Path) -> DeviceIdentity {
    enrollment_expiry(state, 4_102_444_800)
}

fn enrollment_expiry(state: &Path, expires_unix_secs: u64) -> DeviceIdentity {
    let identity = DeviceIdentity::generate();
    let owner = OwnerKey::generate();
    let manifest = Manifest {
        version: 1,
        tenant_id: "personal".into(),
        key_epoch: 1,
        expires_unix_secs,
        readers: vec![Recipient {
            device_id: "reader-host".into(),
            key_id: "reader-1".into(),
            recipient: identity.to_public().to_string(),
        }],
    };
    let signed = gently_raw::sign_manifest(manifest, &owner).unwrap();
    let pin = TrustPin {
        tenant_id: "personal".into(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: 1,
        manifest_digest: gently_raw::manifest_digest(&signed.manifest).unwrap(),
    };
    std::fs::write(
        state.join("manifest.json"),
        serde_json::to_vec(&signed).unwrap(),
    )
    .unwrap();
    std::fs::write(state.join("trust.json"), serde_json::to_vec(&pin).unwrap()).unwrap();
    identity
}

#[test]
fn strict_capture_json_receipt_matches_committed_encrypted_spans() {
    let dir = tempfile::tempdir().unwrap();
    enrollment(dir.path());
    let payload = r#"{"hook_event_name":"UserPromptSubmit","session_id":"receipt-session","turn_id":"receipt-turn","workspace_id":"personal","role":"capture-host","cwd":"/workspace","prompt":"private receipt fixture"}"#;
    let output = run_strict_capture_json(dir.path(), payload)
        .success()
        .get_output()
        .stdout
        .clone();
    let receipt: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(receipt["version"], 1);
    assert_eq!(receipt["captured"], true);
    assert_eq!(receipt["session_id"], "receipt-session");
    assert_eq!(receipt["turn_id"], "receipt-turn");
    assert_eq!(
        receipt["trace_id"],
        gently_core::TraceId::from_session("receipt-session").to_hex()
    );
    let refs = receipt["raw_refs"].as_array().unwrap();
    assert_eq!(refs.len(), 1);
    assert!(refs[0].as_str().is_some_and(|value| !value.is_empty()));

    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let queued = store.outbox_take_batch(10).unwrap();
    assert_eq!(queued.len(), 1);
    assert!(queued[0].1.contains(refs[0].as_str().unwrap()));
    assert!(!String::from_utf8_lossy(&output).contains("private receipt fixture"));
}

#[test]
fn hook_is_silent_exits_zero_and_buffers_length_only_spans() {
    let dir = tempfile::tempdir().unwrap();
    for payload in [
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"itest","cwd":"/w","prompt":"guessable fixture"}"#,
        r#"{"hook_event_name":"PreToolUse","session_id":"itest","cwd":"/w","tool_name":"Bash","tool_use_id":"tu_1","tool_input":{"command":"ls"}}"#,
        r#"{"hook_event_name":"PostToolUse","session_id":"itest","cwd":"/w","tool_name":"Bash","tool_use_id":"tu_1","tool_response":{"ok":true},"duration_ms":5}"#,
    ] {
        run_hook(dir.path(), payload);
    }
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert_eq!(store.outbox_len().unwrap(), 3);
    assert_eq!(store.raw_objects_len().unwrap(), 0);
    let queued = store.outbox_take_batch(10).unwrap();
    for (_, json) in queued {
        assert!(!json.contains(".sha256"));
        assert!(!json.contains(".raw_ref"));
        assert!(!json.contains("guessable fixture"));
    }
}

#[test]
fn raw_capture_encrypts_public_only_and_binds_open_tool_input_to_completed_span() {
    let dir = tempfile::tempdir().unwrap();
    let identity = enrollment(dir.path());
    for payload in [
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"raw-test","prompt":"private prompt fixture"}"#,
        r#"{"hook_event_name":"PreToolUse","session_id":"raw-test","tool_name":"Bash","tool_use_id":"tu_1","tool_input":{"command":"private command fixture"}}"#,
        r#"{"hook_event_name":"PostToolUse","session_id":"raw-test","tool_name":"Bash","tool_use_id":"tu_1","tool_response":{"answer":"private response fixture"}}"#,
    ] {
        run_hook_capture(dir.path(), payload, true);
    }
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert_eq!(store.capture_snapshot().unwrap().counts["encrypted"], 3);
    assert_eq!(store.raw_objects_len().unwrap(), 3);
    let objects = store.raw_objects_pending("personal", 10).unwrap();
    let identities = ReaderIdentities::from_native(vec![identity]);
    let mut fields = std::collections::BTreeMap::new();
    let tool_id = gently_core::SpanId::derive("raw-test", "tool:tu_1").to_hex();
    for object in objects {
        let payload = gently_raw::open(&object, &object.context, &identities).unwrap();
        if payload.fields.contains_key("gently.tool_input") {
            assert!(payload.bindings["gently.tool_input"].contains(&tool_id));
        }
        fields.extend(payload.fields);
    }
    assert_eq!(fields["gently.prompt"], "private prompt fixture");
    assert_eq!(
        fields["gently.tool_input"],
        r#"{"command":"private command fixture"}"#
    );
    assert_eq!(
        fields["gently.tool_response"],
        r#"{"answer":"private response fixture"}"#
    );
    let queued = store.outbox_take_batch(10).unwrap();
    let completed = queued
        .iter()
        .find(|(_, json)| json.contains("\"name\":\"Bash\"") && json.contains("PostToolUse"))
        .unwrap();
    assert!(completed.1.contains("gently.tool_input.raw_ref"));
    assert!(completed.1.contains("gently.tool_response.raw_ref"));
    assert!(!completed.1.contains("private command fixture"));
    assert!(!completed.1.contains(".sha256"));
    assert!(
        !runtime(dir.path()).join("export.log").exists(),
        "capture has no collector credential or private reader key"
    );
}

#[test]
fn repeated_content_has_unrelated_references_and_ciphertext() {
    let dir = tempfile::tempdir().unwrap();
    enrollment(dir.path());
    for _ in 0..2 {
        run_hook_capture(
            dir.path(),
            r#"{"hook_event_name":"UserPromptSubmit","session_id":"repeated","prompt":"same fixture"}"#,
            true,
        );
    }
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let objects = store.raw_objects_pending("personal", 10).unwrap();
    assert_eq!(objects.len(), 2);
    assert_ne!(objects[0].context.raw_ref, objects[1].context.raw_ref);
    assert_ne!(objects[0].ciphertext_b64, objects[1].ciphertext_b64);
}

#[test]
fn encrypted_capture_and_debug_never_persist_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    enrollment(dir.path());
    Command::cargo_bin("gently").unwrap().arg("hook")
        .env("GENTLY_STATE_DIR", dir.path()).env("GENTLY_DEBUG", "1")
        .env("GENTLY_TENANT_ID", "personal").env("GENTLY_DEVICE_ID", "capture-host")
        .env("GENTLY_CAPTURE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", dir.path().join("manifest.json"))
        .env("GENTLY_RAW_TRUST", dir.path().join("trust.json"))
        .env_remove("GENTLY_COLLECTOR_URL").env_remove("GENTLY_TOKEN").env_remove("GENTLY_RAW_IDENTITY")
        .write_stdin(r#"{"hook_event_name":"UserPromptSubmit","session_id":"privacy-test","prompt":"plaintext-canary-unique-fixture"}"#)
        .assert().success().stdout(predicates::str::is_empty());
    assert!(!dir.path().join("raw").exists());
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert_eq!(store.raw_objects_len().unwrap(), 1);
    for entry in std::fs::read_dir(runtime(dir.path())).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = std::fs::read(path).unwrap();
            let canary = b"plaintext-canary-unique-fixture";
            assert!(!bytes.windows(canary.len()).any(|w| w == canary));
        }
    }
}

#[test]
fn untrusted_recipient_policy_fails_capture_without_fallback_or_payload_log() {
    let dir = tempfile::tempdir().unwrap();
    enrollment(dir.path());
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("manifest.json")).unwrap()).unwrap();
    manifest["manifest"]["readers"][0]["recipient"] =
        DeviceIdentity::generate().to_public().to_string().into();
    std::fs::write(
        dir.path().join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    run_hook_capture(
        dir.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"policy-test","prompt":"private invalid-policy canary"}"#,
        true,
    );
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert_eq!(store.raw_objects_len().unwrap(), 0);
    assert_eq!(store.outbox_len().unwrap(), 1);
    assert_eq!(store.open_span_attributes().unwrap().len(), 1);
    assert!(!store.outbox_take_batch(10).unwrap()[0]
        .1
        .contains(".raw_ref"));
    let log = std::fs::read_to_string(runtime(dir.path()).join("hook.log")).unwrap();
    assert!(!log.contains("private invalid-policy canary"));
    assert!(!dir.path().join("raw").exists());
}

#[test]
fn missing_recipient_policy_fails_capture_silently() {
    let dir = tempfile::tempdir().unwrap();
    run_hook_capture(
        dir.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"missing-policy","prompt":"fixture"}"#,
        true,
    );
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert_eq!(store.raw_objects_len().unwrap(), 0);
    assert_eq!(store.outbox_len().unwrap(), 1);
    assert!(!store.outbox_take_batch(10).unwrap()[0]
        .1
        .contains(".raw_ref"));
}

#[test]
fn expired_policy_preserves_metadata_and_never_creates_raw_references() {
    let dir = tempfile::tempdir().unwrap();
    enrollment_expiry(dir.path(), 1);
    run_hook_capture(
        dir.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"expired","prompt":"expired policy private fixture"}"#,
        true,
    );
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert_eq!(store.raw_objects_len().unwrap(), 0);
    let queued = store.outbox_take_batch(10).unwrap();
    assert_eq!(queued.len(), 1);
    assert!(queued[0].1.contains("gently.prompt.bytes"));
    assert!(!queued[0].1.contains(".raw_ref"));
    assert!(!queued[0].1.contains("expired policy private fixture"));
    assert_eq!(
        store.capture_snapshot().unwrap().counts["policy_expired"],
        1
    );
}

#[test]
fn capture_failure_preserves_authenticated_refs_inherited_from_open_tool() {
    let dir = tempfile::tempdir().unwrap();
    let identity = enrollment(dir.path());
    run_hook_capture(
        dir.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"inherited","prompt":"fixture"}"#,
        true,
    );
    run_hook_capture(
        dir.path(),
        r#"{"hook_event_name":"PreToolUse","session_id":"inherited","tool_name":"Bash","tool_use_id":"tool_1","tool_input":{"command":"private input fixture"}}"#,
        true,
    );
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let input = store
        .raw_objects_pending("personal", 10)
        .unwrap()
        .into_iter()
        .find(|object| object.context.event == "PreToolUse")
        .unwrap();
    std::fs::remove_file(dir.path().join("manifest.json")).unwrap();
    run_hook_capture(
        dir.path(),
        r#"{"hook_event_name":"PostToolUse","session_id":"inherited","tool_name":"Bash","tool_use_id":"tool_1","tool_response":{"answer":"private output fixture"}}"#,
        true,
    );
    assert_eq!(store.raw_objects_len().unwrap(), 2);
    let queued = store.outbox_take_batch(10).unwrap();
    let completed = queued
        .iter()
        .find(|(_, json)| json.contains("\"name\":\"Bash\"") && json.contains("PostToolUse"))
        .unwrap();
    assert!(completed.1.contains(&input.context.raw_ref));
    assert!(completed.1.contains("gently.tool_input.raw_ref"));
    assert!(completed.1.contains("gently.tool_response.bytes"));
    assert!(!completed.1.contains("gently.tool_response.raw_ref"));
    assert!(!completed.1.contains("private input fixture"));
    assert!(!completed.1.contains("private output fixture"));
    let payload = gently_raw::open(
        &input,
        &input.context,
        &ReaderIdentities::from_native(vec![identity]),
    )
    .unwrap();
    assert_eq!(
        payload.fields["gently.tool_input"],
        r#"{"command":"private input fixture"}"#
    );
    assert!(payload.bindings["gently.tool_input"]
        .contains(&gently_core::SpanId::derive("inherited", "tool:tool_1").to_hex()));
}

#[test]
fn large_raw_payload_is_chunked_encrypted_and_reassembled() {
    let dir = tempfile::tempdir().unwrap();
    let identity = enrollment(dir.path());
    let payload = serde_json::json!({"hook_event_name":"UserPromptSubmit","session_id":"large-fixture","prompt":"large-private-fixture".repeat(20_000)}).to_string();
    run_hook_capture(dir.path(), &payload, true);
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert!(store.raw_objects_len().unwrap() > 1);
    let queued = store.outbox_take_batch(10).unwrap();
    assert_eq!(queued.len(), 1);
    assert!(queued[0].1.contains("gently.prompt.bytes"));
    assert!(queued[0].1.contains("gently.prompt.raw_ref"));
    assert!(!queued[0].1.contains("large-private-fixture"));
    assert_eq!(store.capture_snapshot().unwrap().counts["encrypted"], 1);
    let pending = store.open_span_attributes().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].1.contains("gently.prompt.raw_ref"));

    let database = rusqlite::Connection::open(runtime(dir.path()).join("state.db")).unwrap();
    let mut statement = database
        .prepare("SELECT object_json FROM raw_objects WHERE tenant_id = 'personal'")
        .unwrap();
    let objects: Vec<gently_raw::RawObject> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
        .collect();
    let refs: Vec<_> = objects.iter().collect();
    let identities = ReaderIdentities::from_native(vec![identity]);
    let opened = gently_raw::open_all(&refs, &identities).unwrap();
    let manifest_index = opened
        .iter()
        .position(|value| gently_raw::chunk_manifest(value).unwrap().is_some())
        .unwrap();
    let manifest = &opened[manifest_index];
    let descriptors = gently_raw::chunk_manifest(manifest).unwrap().unwrap();
    let mut chunk_objects = Vec::new();
    for descriptor in &descriptors.chunks {
        let object = objects
            .iter()
            .find(|value| value.context.raw_ref == descriptor.raw_ref)
            .unwrap();
        chunk_objects.push(object);
    }
    let pieces = gently_raw::open_all(&chunk_objects, &identities).unwrap();
    let assembled = gently_raw::assemble_chunked(manifest, &pieces).unwrap();
    assert_eq!(
        assembled.fields["gently.prompt"],
        "large-private-fixture".repeat(20_000)
    );
}

#[test]
fn malformed_payload_still_exits_zero_and_silent() {
    let dir = tempfile::tempdir().unwrap();
    Command::cargo_bin("gently")
        .unwrap()
        .arg("hook")
        .env("GENTLY_STATE_DIR", dir.path())
        .env_remove("GENTLY_TOKEN")
        .write_stdin("not json at all")
        .assert()
        .success()
        .stdout(predicates::str::is_empty());
}

#[test]
fn multi_span_event_uses_one_envelope() {
    let dir = tempfile::tempdir().unwrap();
    Command::cargo_bin("gently").unwrap().arg("hook").arg("--harness").arg("codex")
        .env("GENTLY_STATE_DIR", dir.path()).env_remove("GENTLY_TOKEN").env("GENTLY_CAPTURE_RAW_VALUES", "0")
        .env("GENTLY_TENANT_ID", "personal").env("GENTLY_DEVICE_ID", "capture-host")
        .write_stdin(r#"{"hook_event_name":"PostToolUse","session_id":"missed-pre","turn_id":"t","tool_name":"Bash","tool_use_id":"u","tool_response":"opaque"}"#)
        .assert().success().stdout(predicates::str::is_empty());
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert_eq!(store.outbox_len().unwrap(), 1);
    let rows = store.outbox_take_batch(10).unwrap();
    let req: serde_json::Value = serde_json::from_str(&rows[0].1).unwrap();
    assert_eq!(
        req["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(!runtime(dir.path()).join("export.log").exists());
}

#[test]
fn immutable_receipts_retain_resume_estimates_after_later_session_updates() {
    let dir = tempfile::tempdir().unwrap();
    for payload in [
        r#"{"hook_event_name":"SessionStart","session_id":"resume-metadata","source":"resume","context_tokens":10,"estimated_cache_write_usd":0.123456789012345678901}"#,
        r#"{"hook_event_name":"SessionStart","session_id":"resume-metadata","source":"resume","context_tokens":20,"estimated_cache_write_usd":0.234567890123456789012}"#,
        r#"{"hook_event_name":"SessionEnd","session_id":"resume-metadata","reason":"other"}"#,
    ] {
        run_hook(dir.path(), payload);
    }
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let spans: Vec<serde_json::Value> = store
        .outbox_take_batch(10)
        .unwrap()
        .iter()
        .flat_map(|(_, body)| {
            let req: serde_json::Value = serde_json::from_str(body).unwrap();
            req["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect();
    let receipts: Vec<_> = spans
        .iter()
        .filter(|s| s["name"] == "hook:SessionStart")
        .collect();
    assert_eq!(receipts.len(), 2);
    assert_ne!(receipts[0]["spanId"], receipts[1]["spanId"]);
    for (receipt, tokens, cost) in [
        (receipts[0], "10", "0.123456789012345678901"),
        (receipts[1], "20", "0.234567890123456789012"),
    ] {
        let attrs: std::collections::HashMap<_, _> = receipt["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| {
                (
                    a["key"].as_str().unwrap(),
                    a["value"]["stringValue"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(attrs.get("gently.context_tokens"), Some(&tokens));
        assert_eq!(attrs.get("gently.estimated_cache_write_usd"), Some(&cost));
        assert_eq!(attrs.get("gently.source"), Some(&"resume"));
        assert!(!attrs.contains_key("gently.tool_name"));
    }
    assert_eq!(store.raw_objects_len().unwrap(), 0);
}

#[test]
fn tool_invocation_ids_survive_aggregation_without_counting_permission_markers_as_tools() {
    for harness in ["claude", "codex"] {
        let dir = tempfile::tempdir().unwrap();
        for event in [
            "UserPromptSubmit",
            "PermissionRequest",
            "PreToolUse",
            "PostToolUse",
        ] {
            let payload = serde_json::json!({"hook_event_name":event,"session_id":"tool-correlation",
                "prompt_id":"p","turn_id":"p","tool_name":"Bash","tool_use_id":"invocation-1",
                "tool_input":{"command":"private command"}});
            Command::cargo_bin("gently")
                .unwrap()
                .args(["hook", "--harness", harness])
                .env("GENTLY_STATE_DIR", dir.path())
                .env("GENTLY_TENANT_ID", "personal")
                .env("GENTLY_DEVICE_ID", "capture-host")
                .env_remove("GENTLY_TOKEN")
                .env("GENTLY_CAPTURE_RAW_VALUES", "0")
                .write_stdin(payload.to_string())
                .assert()
                .success()
                .stdout(predicates::str::is_empty());
        }
        let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
        let envelopes = store.outbox_take_batch(10).unwrap();
        let spans: Vec<serde_json::Value> = envelopes
            .iter()
            .flat_map(|(_, body)| {
                let req: serde_json::Value = serde_json::from_str(body).unwrap();
                req["resourceSpans"][0]["scopeSpans"][0]["spans"]
                    .as_array()
                    .unwrap()
                    .clone()
            })
            .collect();
        let attrs = |span: &serde_json::Value| -> std::collections::HashMap<String, String> {
            span["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| {
                    (
                        a["key"].as_str().unwrap().to_string(),
                        a["value"]["stringValue"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        };
        let tools: Vec<_> = spans.iter().filter(|s| s["name"] == "Bash").collect();
        assert_eq!(tools.len(), 2);
        for tool in &tools {
            assert_eq!(
                attrs(tool).get("gently.tool_use_id").map(String::as_str),
                Some("invocation-1"),
                "{harness}: aggregate must expose its invocation ID"
            );
            assert_eq!(
                attrs(tool).get("gently.turn_id").map(String::as_str),
                Some("p"),
                "{harness}: tool spans are stamped with their turn"
            );
        }
        assert_eq!(tools[0]["spanId"], tools[1]["spanId"]);
        let permission = spans
            .iter()
            .find(|s| s["name"] == "PermissionRequest")
            .unwrap();
        let metadata = attrs(permission);
        assert!(
            !metadata.contains_key("gently.tool_name"),
            "observers must not become tool rows in collector rollups"
        );
        assert_eq!(
            metadata.get("gently.hook.tool_name").map(String::as_str),
            Some("Bash")
        );
        assert_eq!(
            metadata.get("gently.hook.tool_use_id").map(String::as_str),
            Some("invocation-1")
        );
        assert!(metadata.contains_key("gently.tool_input.bytes"));
        assert_eq!(
            metadata.get("gently.turn_id").map(String::as_str),
            Some("p"),
            "{harness}: receipts are stamped with the turn"
        );
        assert!(!envelopes
            .iter()
            .any(|(_, body)| body.contains("private command")));
    }
}

#[test]
fn failed_queue_write_does_not_consume_first_sight_of_an_inferred_turn() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(runtime(dir.path())).unwrap();
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let fault = rusqlite::Connection::open(runtime(dir.path()).join("state.db")).unwrap();
    fault.execute_batch("CREATE TRIGGER fail_queue BEFORE INSERT ON outbox BEGIN SELECT RAISE(FAIL, 'fixture queue failure'); END;").unwrap();
    let payload = r#"{"hook_event_name":"PostToolUse","session_id":"atomic-inferred","turn_id":"continuation","tool_name":"shell_command","tool_use_id":"u","tool_response":"opaque"}"#;
    let invoke = || {
        Command::cargo_bin("gently")
            .unwrap()
            .args(["hook", "--harness", "codex"])
            .env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env_remove("GENTLY_TOKEN")
            .env("GENTLY_CAPTURE_RAW_VALUES", "0")
            .write_stdin(payload)
            .assert()
            .success()
            .stdout(predicates::str::is_empty());
    };
    invoke();
    assert_eq!(store.outbox_len().unwrap(), 0);
    assert!(store
        .peek_open("atomic-inferred", "turn:continuation")
        .unwrap()
        .is_none());
    fault.execute_batch("DROP TRIGGER fail_queue;").unwrap();
    invoke();
    let rows = store.outbox_take_batch(10).unwrap();
    assert_eq!(rows.len(), 1);
    let envelope: serde_json::Value = serde_json::from_str(&rows[0].1).unwrap();
    let spans = envelope["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    let turn = spans
        .iter()
        .find(|s| s["name"] == "turn:1")
        .expect("retry must still emit the inferred parent");
    let tool = spans.iter().find(|s| s["name"] == "shell_command").unwrap();
    assert_eq!(tool["parentSpanId"], turn["spanId"]);
}

#[test]
fn tool_open_is_visible_without_a_close_and_finalizes_with_the_same_identity() {
    for harness in ["claude", "codex"] {
        let dir = tempfile::tempdir().unwrap();
        let invoke = |event: &str, input: serde_json::Value| {
            let payload = serde_json::json!({"hook_event_name":event,"session_id":"unfinished","turn_id":"t","prompt_id":"t","tool_name":"Bash","tool_use_id":"u","tool_input":input});
            Command::cargo_bin("gently")
                .unwrap()
                .args(["hook", "--harness", harness])
                .env("GENTLY_STATE_DIR", dir.path())
                .env("GENTLY_TENANT_ID", "personal")
                .env("GENTLY_DEVICE_ID", "capture-host")
                .env_remove("GENTLY_TOKEN")
                .env("GENTLY_CAPTURE_RAW_VALUES", "0")
                .write_stdin(payload.to_string())
                .assert()
                .success()
                .stdout(predicates::str::is_empty());
        };
        invoke("UserPromptSubmit", serde_json::Value::Null);
        invoke(
            "PreToolUse",
            serde_json::json!({"command":"private command"}),
        );
        let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
        let rows = store.outbox_take_batch(10).unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&rows[1].1).unwrap();
        let open = envelope["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "Bash")
            .expect("an interrupted tool still needs its own provisional aggregate");
        assert_eq!(open["kind"], 3);
        assert_eq!(open["status"]["code"], 0);
        assert_eq!(open["startTimeUnixNano"], open["endTimeUnixNano"]);
        assert!(!rows[1].1.contains("private command"));
        invoke("PostToolUse", serde_json::Value::Null);
        let rows = store.outbox_take_batch(10).unwrap();
        let envelope: serde_json::Value = serde_json::from_str(&rows[2].1).unwrap();
        let closed = envelope["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "Bash")
            .unwrap();
        assert_eq!(closed["spanId"], open["spanId"]);
        assert_eq!(closed["parentSpanId"], open["parentSpanId"]);
        assert_eq!(closed["startTimeUnixNano"], open["startTimeUnixNano"]);
    }
}

#[test]
fn encrypted_receipt_retains_precise_nested_and_future_payload_fields() {
    let dir = tempfile::tempdir().unwrap();
    let identity = enrollment(dir.path());
    let raw = r#"{"hook_event_name":"PostCompact","session_id":"future","compact_summary":"private summary","future":{"number":0.123456789012345678901,"huge":1e400,"$serde_json::private::Number":"literal"}}"#;
    run_hook_capture(dir.path(), raw, true);
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let objects = store.raw_objects_pending("personal", 10).unwrap();
    assert_eq!(objects.len(), 1);
    let object = &objects[0];
    let payload = gently_raw::open(
        object,
        &object.context,
        &ReaderIdentities::from_native(vec![identity]),
    )
    .unwrap();
    let captured = &payload.fields["gently.hook_payload"];
    assert!(captured.contains("0.123456789012345678901"));
    assert!(captured.contains("1e+400") || captured.contains("1e400"));
    assert!(captured.contains("$serde_json::private::Number"));
    let queued = store.outbox_take_batch(10).unwrap();
    let req: serde_json::Value = serde_json::from_str(&queued[0].1).unwrap();
    let spans = req["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    // Point event: the marker span itself owns the payload ref; no receipt.
    assert!(spans.iter().all(|span| span["name"] != "hook:PostCompact"));
    let receipt = spans
        .iter()
        .find(|span| span["name"] == "PostCompact")
        .unwrap();
    assert!(payload.bindings["gently.hook_payload"]
        .contains(&receipt["spanId"].as_str().unwrap().to_string()));
    assert!(!queued[0].1.contains("private summary"));
    assert!(!queued[0].1.contains(".sha256"));
}

#[test]
fn capture_health_json_is_keyless_and_contains_no_payloads() {
    let dir = tempfile::tempdir().unwrap();
    enrollment_expiry(dir.path(), 1);
    run_hook_capture(
        dir.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"synthetic","prompt":"health-private-canary"}"#,
        true,
    );
    let output = Command::cargo_bin("gently")
        .unwrap()
        .args(["status", "--json"])
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env("GENTLY_CAPTURE_RAW_VALUES", "1")
        .env("GENTLY_RAW_MANIFEST", dir.path().join("manifest.json"))
        .env("GENTLY_RAW_TRUST", dir.path().join("trust.json"))
        .env("GENTLY_RAW_IDENTITY", dir.path().join("missing-reader.age"))
        .env_remove("GENTLY_TOKEN")
        .assert()
        .success();
    let health: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(health["capture"]["degraded"], true);
    assert_eq!(health["capture"]["counts"]["policy_expired"], 1);
    assert_eq!(health["policy"]["state"], "expired");
    assert_eq!(health["policy"]["expires_unix_secs"], 1);
    assert_eq!(health["raw"]["pending_bytes"], 0);
    assert_eq!(health["raw"]["quarantined_bytes"], 0);
    assert!(health["raw"]["last_rejection_status"].is_null());
    assert!(health["raw"]["budget_bytes"].is_null());
    assert!(health["capture"]["last_capture_unix_nano"]
        .as_u64()
        .is_some());
    assert!(!health.to_string().contains("health-private-canary"));
    assert!(output.get_output().stderr.is_empty());
}

#[test]
fn missing_policy_is_observable_while_disabled_capture_is_healthy() {
    let dir = tempfile::tempdir().unwrap();
    let payload = r#"{"hook_event_name":"UserPromptSubmit","session_id":"synthetic","prompt":"never persist this fixture"}"#;
    run_hook_capture(dir.path(), payload, true);
    run_hook_capture(dir.path(), payload, false);
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let health = store.capture_snapshot().unwrap();
    assert_eq!(health.counts["policy_unavailable"], 1);
    assert_eq!(health.counts["metadata_only"], 1);
    assert_eq!(
        health.last_outcome,
        Some(gently_store::CaptureOutcome::MetadataOnly)
    );
}

#[test]
fn strict_supervisor_capture_failure_is_persisted_for_completeness() {
    let dir = tempfile::tempdir().unwrap();
    let failed = run_strict_capture(
        dir.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"strict-fail","cwd":"/workspace","workspace_id":"personal","role":"capture-host","prompt":"synthetic failure fixture"}"#,
    );
    failed
        .failure()
        .stderr(predicates::str::contains("encrypted raw policy"));

    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert_eq!(store.outbox_len().unwrap(), 0);
    assert_eq!(store.raw_objects_len().unwrap(), 0);
    let health = store.capture_snapshot().unwrap();
    assert_eq!(health.counts["policy_unavailable"], 1);
    assert_eq!(health.counts["encrypted"], 0);
    assert_eq!(
        health.last_outcome,
        Some(gently_store::CaptureOutcome::PolicyUnavailable)
    );

    let oversized = format!("{{\"fixture\":\"{}\"}}", "x".repeat(8 * 1024 * 1024));
    run_strict_capture(dir.path(), &oversized)
        .failure()
        .stderr(predicates::str::contains("8 MiB limit"));
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let health = store.capture_snapshot().unwrap();
    assert_eq!(health.counts["policy_unavailable"], 1);
    assert_eq!(health.counts["oversized"], 1);
    assert_eq!(health.counts["encrypted"], 0);
}

#[test]
fn failed_encrypted_and_metadata_transactions_record_capture_failure() {
    let dir = tempfile::tempdir().unwrap();
    enrollment(dir.path());
    std::fs::create_dir_all(runtime(dir.path())).unwrap();
    let db = runtime(dir.path()).join("state.db");
    {
        let _ = Store::open(&db).unwrap();
    }
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection.execute_batch("CREATE TRIGGER synthetic_failure BEFORE INSERT ON outbox BEGIN SELECT RAISE(FAIL, 'synthetic failure'); END;").unwrap();
    run_hook_capture(
        dir.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"synthetic","prompt":"double-failure-canary"}"#,
        true,
    );
    let store = Store::open(&db).unwrap();
    assert_eq!(store.outbox_len().unwrap(), 0);
    assert_eq!(store.raw_objects_len().unwrap(), 0);
    let health = store.capture_snapshot().unwrap();
    assert_eq!(
        health.last_outcome,
        Some(gently_store::CaptureOutcome::CaptureFailed)
    );
    assert_eq!(health.counts["capture_failed"], 1);
    assert_eq!(health.counts["raw_store_failed"], 0);
    assert_eq!(health.counts["encrypted"], 0);
}

#[test]
fn ciphertext_store_failure_preserves_metadata_and_is_not_a_sealing_failure() {
    let dir = tempfile::tempdir().unwrap();
    enrollment(dir.path());
    std::fs::create_dir_all(runtime(dir.path())).unwrap();
    let db = runtime(dir.path()).join("state.db");
    {
        let _ = Store::open(&db).unwrap();
    }
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection.execute_batch("CREATE TRIGGER fail_ciphertext BEFORE INSERT ON raw_objects BEGIN SELECT RAISE(FAIL, 'synthetic ciphertext write failure'); END;").unwrap();
    run_hook_capture(
        dir.path(),
        r#"{"hook_event_name":"UserPromptSubmit","session_id":"synthetic","prompt":"store-failure-canary"}"#,
        true,
    );
    let store = Store::open(&db).unwrap();
    let health = store.capture_snapshot().unwrap();
    assert_eq!(
        health.last_outcome,
        Some(gently_store::CaptureOutcome::RawStoreFailed)
    );
    assert_eq!(health.counts["raw_store_failed"], 1);
    assert_eq!(health.counts["capture_failed"], 0);
    assert_eq!(health.counts["seal_failed"], 0);
    assert_eq!(health.counts["encrypted"], 0);
    assert_eq!(store.raw_objects_len().unwrap(), 0);
    let queued = store.outbox_take_batch(10).unwrap();
    assert_eq!(queued.len(), 1);
    assert!(!queued[0].1.contains(".raw_ref"));
    assert!(!queued[0].1.contains("store-failure-canary"));
}

fn queued_span_names(store: &Store) -> Vec<String> {
    store
        .outbox_take_batch(100)
        .unwrap()
        .iter()
        .flat_map(|(_, body)| {
            let req: serde_json::Value = serde_json::from_str(body).unwrap();
            req["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .unwrap()
                .clone()
        })
        .map(|span| span["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn point_events_skip_receipt_but_lifecycle_events_keep_it_because_attrs_get_replaced() {
    let dir = tempfile::tempdir().unwrap();
    for payload in [
        r#"{"hook_event_name":"CwdChanged","session_id":"pt","cwd":"/x"}"#,
        r#"{"hook_event_name":"PermissionRequest","session_id":"pt","tool_name":"Bash"}"#,
        r#"{"hook_event_name":"PreToolUse","session_id":"pt","tool_name":"Bash","tool_use_id":"u1"}"#,
        r#"{"hook_event_name":"PostToolUse","session_id":"pt","tool_name":"Bash","tool_use_id":"u1"}"#,
    ] {
        run_hook(dir.path(), payload);
    }
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let names = queued_span_names(&store);
    for point in ["hook:CwdChanged", "hook:PermissionRequest"] {
        assert!(
            !names.iter().any(|n| n == point),
            "{point} duplicates its span"
        );
    }
    for kept in [
        "CwdChanged",
        "PermissionRequest",
        "hook:PreToolUse",
        "hook:PostToolUse",
    ] {
        assert!(
            names.iter().any(|n| n == kept),
            "{kept} missing from {names:?}"
        );
    }
}

#[test]
fn post_tool_batch_records_lengths_but_seals_nothing_because_calls_are_sealed_already() {
    let dir = tempfile::tempdir().unwrap();
    enrollment(dir.path());
    let payload = r#"{"hook_event_name":"PostToolBatch","session_id":"batch","tool_calls":[{"tool_name":"Read","tool_use_id":"tu_a","tool_response":"private response fixture"}]}"#;
    run_hook_capture(dir.path(), payload, true);
    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    assert_eq!(store.raw_objects_len().unwrap(), 0);
    let counts = store.capture_snapshot().unwrap().counts;
    assert_eq!(counts["metadata_only"], 1);
    assert_eq!(counts["policy_unavailable"], 0);
    let queued = store.outbox_take_batch(10).unwrap();
    let body = &queued[0].1;
    assert!(body.contains("gently.tool_calls.bytes"));
    assert!(body.contains("gently.tool_calls.ids"));
    assert!(body.contains("gently.hook_payload.bytes"));
    assert!(!body.contains("raw_ref"));
    assert!(!body.contains("private response fixture"));
}

#[test]
fn antigravity_hooks_capture_lifecycle_receipts_and_encrypted_raw_with_empty_stdout() {
    let dir = tempfile::tempdir().unwrap();
    enrollment(dir.path());
    let payloads = [
        r#"{"hookEventName":"SessionStart","conversationId":"ag-1","rootConversationId":"ag-1","cwd":"/workspace/demo","modelName":"gemini-4-carbon-low","transcriptPath":"/tmp/t.jsonl"}"#,
        r#"{"hookEventName":"PreInvocation","conversationId":"ag-1","rootConversationId":"ag-1","invocationNum":0,"initialNumSteps":1,"lastUserInput":"private antigravity prompt"}"#,
        r#"{"hookEventName":"PreToolUse","conversationId":"ag-1","rootConversationId":"ag-1","stepIdx":2,"toolCall":{"id":"call_ag_1","name":"run_command","args":{"CommandLine":"private_cmd"}}}"#,
        r#"{"hookEventName":"PostToolUse","conversationId":"ag-1","rootConversationId":"ag-1","stepIdx":2,"error":"","result":"private tool output","toolCall":{"id":"call_ag_1","name":"run_command","args":{"CommandLine":"private_cmd"}}}"#,
        r#"{"hookEventName":"PostInvocation","conversationId":"ag-1","rootConversationId":"ag-1","invocationNum":0,"initialNumSteps":1}"#,
        r#"{"hookEventName":"Stop","conversationId":"ag-1","rootConversationId":"ag-1","executionNum":0,"terminationReason":"NO_TOOL_CALL","error":"","fullyIdle":true,"continuationActive":false}"#,
    ];
    for payload in payloads {
        let out = Command::cargo_bin("gently")
            .unwrap()
            .args(["hook", "--harness", "antigravity"])
            .env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env("GENTLY_CAPTURE_RAW_VALUES", "1")
            .env("GENTLY_RAW_MANIFEST", dir.path().join("manifest.json"))
            .env("GENTLY_RAW_TRUST", dir.path().join("trust.json"))
            .env_remove("GENTLY_RAW_IDENTITY")
            .env_remove("GENTLY_TOKEN")
            .env_remove("GENTLY_COLLECTOR_URL")
            .write_stdin(payload)
            .assert()
            .success();
        assert!(
            out.get_output().stdout.is_empty(),
            "antigravity hook must emit empty stdout"
        );
    }

    let store = Store::open(&runtime(dir.path()).join("state.db")).unwrap();
    let names = queued_span_names(&store);
    for expected in [
        "session",
        "hook:SessionStart",
        "turn:1",
        "hook:PreInvocation",
        "run_command",
        "hook:PreToolUse",
        "hook:PostToolUse",
        "PostInvocation",
        "hook:Stop",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing {expected} in {names:?}"
        );
    }
    assert!(!names.iter().any(|n| n == "hook:PostInvocation"));
    assert_eq!(store.raw_objects_len().unwrap(), 6);

    let queued = store.outbox_take_batch(20).unwrap();
    let combined = queued
        .iter()
        .map(|(_, body)| body.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(combined.contains(r#""stringValue":"antigravity""#));
    assert!(combined.contains("gently.hook.tool_use_id"));
    assert!(combined.contains("call_ag_1"));
    assert!(combined.contains("gently.prompt.raw_ref"));
    assert!(combined.contains("gently.tool_input.raw_ref"));
    assert!(combined.contains("gently.tool_response.raw_ref"));
    assert!(!combined.contains("private antigravity prompt"));
    assert!(!combined.contains("private_cmd"));
    assert!(!combined.contains("private tool output"));

    // Counter-keyed turns stamp deterministic `turn:1` onto every turn member and
    // turn-scoped hook receipt, while leaving session lifecycle spans untagged.
    let all_spans: Vec<serde_json::Value> = queued
        .iter()
        .flat_map(|(_, body)| {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            v["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect();
    for span in &all_spans {
        let name = span["name"].as_str().unwrap();
        let turn_id = span["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|attr| attr["key"] == "gently.turn_id")
            .and_then(|attr| attr["value"]["stringValue"].as_str());
        if matches!(name, "session" | "hook:SessionStart") {
            assert_eq!(turn_id, None, "{name} should not carry gently.turn_id");
        } else {
            assert_eq!(
                turn_id,
                Some("turn:1"),
                "{name} should carry synthetic turn:1"
            );
        }
    }
}
