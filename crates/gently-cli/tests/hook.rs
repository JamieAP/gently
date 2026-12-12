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
    let identity = gently_raw::generate_device_identity();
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
        fields.extend(payload.fields.clone());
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
    manifest["manifest"]["readers"][0]["recipient"] = gently_raw::generate_device_identity()
        .to_public()
        .to_string()
        .into();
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
    // Provisional turn:1 + one-time inferred session root.
    assert_eq!(store.open_span_attributes().unwrap().len(), 2);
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
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().any(|(_, a)| a.contains("gently.prompt.raw_ref")));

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
        4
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

/// Every span queued in the outbox, flattened from its OTLP envelopes.
fn queued_spans(state: &Path) -> Vec<serde_json::Value> {
    let store = Store::open(&runtime(state).join("state.db")).unwrap();
    store
        .outbox_take_batch(1_000)
        .unwrap()
        .into_iter()
        .flat_map(|(_, body)| {
            let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
            envelope["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .unwrap()
                .clone()
        })
        .collect()
}

fn span_attr<'a>(span: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    span["attributes"]
        .as_array()?
        .iter()
        .find(|a| a["key"] == key)?["value"]["stringValue"]
        .as_str()
}

#[test]
fn a_permission_refused_call_closes_with_error_through_its_batch_and_seals_nothing_new() {
    // Claude Code 2.1.332 sequence for a call whose permission prompt is
    // refused: PreToolUse, PermissionRequest (no tool_use_id), PostToolBatch
    // listing the call, Stop. No PostToolUse or PostToolUseFailure follows.
    let dir = tempfile::tempdir().unwrap();
    enrollment(dir.path());
    let common =
        r#""session_id":"refused","prompt_id":"p1","cwd":"/w","permission_mode":"default""#;
    for payload in [
        format!(
            r#"{{"hook_event_name":"PreToolUse",{common},"tool_name":"Bash","tool_use_id":"tu_refused","tool_input":{{"command":"synthetic"}}}}"#
        ),
        format!(
            r#"{{"hook_event_name":"PermissionRequest",{common},"tool_name":"Bash","tool_input":{{"command":"synthetic"}}}}"#
        ),
        format!(
            r#"{{"hook_event_name":"PostToolBatch",{common},"tool_calls":[{{"tool_name":"Bash","tool_use_id":"tu_refused","tool_input":{{}},"tool_response":"synthetic refusal text"}}]}}"#
        ),
        format!(
            r#"{{"hook_event_name":"Stop",{common},"stop_hook_active":false,"background_tasks":[],"session_crons":[]}}"#
        ),
    ] {
        run_hook_capture(dir.path(), &payload, true);
    }
    let spans = queued_spans(dir.path());
    let tool: Vec<_> = spans
        .iter()
        .filter(|s| s["name"] == "Bash" && s["kind"] == 3)
        .collect();
    assert_eq!(tool.len(), 2, "provisional open, then the batch close");
    assert_eq!(tool[0]["spanId"], tool[1]["spanId"]);
    let closed = tool[1];
    assert_eq!(closed["status"]["code"], 2, "{closed}");
    assert_eq!(span_attr(closed, "gently.error_type"), Some("not_executed"));
    assert_eq!(span_attr(closed, "gently.tool_state"), Some("closed"));
    assert_eq!(span_attr(closed, "gently.turn_id"), Some("p1"));
    let batch = spans.iter().find(|s| s["name"] == "PostToolBatch").unwrap();
    assert!(span_attr(batch, "gently.hook_payload.bytes").is_some());
    assert!(
        spans.iter().all(|s| s["name"] != "hook:PostToolBatch"),
        "a batch stays a point event with no separate receipt"
    );
    assert!(!spans
        .iter()
        .any(|s| s.to_string().contains("synthetic refusal text")));
}

fn run_hook_harness(state_dir: &Path, harness: &str, payload: &str) {
    Command::cargo_bin("gently")
        .unwrap()
        .args(["hook", "--harness", harness])
        .env("GENTLY_STATE_DIR", state_dir)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_COLLECTOR_URL")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_CAPTURE_RAW_VALUES", "0")
        .write_stdin(payload)
        .assert()
        .success()
        .stdout(predicates::str::is_empty());
}

#[test]
fn a_codex_call_without_a_result_hook_is_an_error_when_its_turn_stops() {
    // Codex 0.172.0 runs PostToolUse only after a handler succeeds, so a
    // failed apply_patch reports nothing between PreToolUse and Stop.
    let dir = tempfile::tempdir().unwrap();
    let common = r#""session_id":"codex-s","turn_id":"t1","cwd":"/w","transcript_path":null,"model":"m","permission_mode":"default""#;
    for payload in [
        format!(
            r#"{{"hook_event_name":"PreToolUse",{common},"tool_name":"apply_patch","tool_input":{{"command":"synthetic"}},"tool_use_id":"call_fail"}}"#
        ),
        format!(
            r#"{{"hook_event_name":"PreToolUse",{common},"tool_name":"Bash","tool_input":{{"command":"synthetic"}},"tool_use_id":"call_ok"}}"#
        ),
        format!(
            r#"{{"hook_event_name":"PostToolUse",{common},"tool_name":"Bash","tool_input":{{"command":"synthetic"}},"tool_response":"synthetic output","tool_use_id":"call_ok"}}"#
        ),
        format!(
            r#"{{"hook_event_name":"Stop",{common},"stop_hook_active":false,"last_assistant_message":null}}"#
        ),
    ] {
        run_hook_harness(dir.path(), "codex", &payload);
    }
    let spans = queued_spans(dir.path());
    let last = |name: &str| {
        spans
            .iter()
            .rfind(|s| s["name"] == name && s["kind"] == 3)
            .unwrap()
            .clone()
    };
    let failed = last("apply_patch");
    assert_eq!(failed["status"]["code"], 2, "{failed}");
    assert_eq!(span_attr(&failed, "gently.error_type"), Some("no_result"));
    assert_eq!(span_attr(&failed, "gently.turn_id"), Some("t1"));
    let ok = last("Bash");
    assert!(ok["status"]["code"].as_u64().unwrap_or(0) != 2, "{ok}");
}

#[test]
fn a_subagent_stop_that_never_started_adds_no_agent_span() {
    // Claude fires SubagentStop for internal loops that had no SubagentStart
    // and ran no tools; such an event is kept only as its receipt.
    let dir = tempfile::tempdir().unwrap();
    run_hook_harness(
        dir.path(),
        "claude",
        r#"{"hook_event_name":"SubagentStop","session_id":"phantom","prompt_id":"p1","cwd":"/w","agent_id":"a0000000000000001","agent_type":"","stop_hook_active":false,"last_assistant_message":"synthetic","background_tasks":[],"session_crons":[]}"#,
    );
    let spans = queued_spans(dir.path());
    assert!(
        spans
            .iter()
            .all(|s| !s["name"].as_str().unwrap().starts_with("agent:")),
        "{spans:?}"
    );
    assert!(spans.iter().any(|s| s["name"] == "hook:SubagentStop"));
}

#[test]
fn a_codex_model_response_becomes_one_usage_span_in_its_turn() {
    // Codex 0.172.0 PostModelRequest input; values invented. Reported twice
    // (a retried hook) it must still be one span.
    let dir = tempfile::tempdir().unwrap();
    let payload = r#"{"kind":"sampling","request_id":"req-9","attempt_number":1,"session_id":"codex-u","thread_id":"codex-u","turn_id":"t1","cwd":"/w","transcript_path":null,"model":"gpt-test","hook_event_name":"PostModelRequest","status":"completed","error":null,"response_id":"resp-9","token_usage":{"input_tokens":500,"cached_input_tokens":400,"cache_write_input_tokens":0,"output_tokens":20,"reasoning_output_tokens":5,"total_tokens":520}}"#;
    run_hook_harness(dir.path(), "codex", payload);
    run_hook_harness(dir.path(), "codex", payload);
    let spans = queued_spans(dir.path());
    let requests: Vec<_> = spans
        .iter()
        .filter(|s| s["name"] == "model_request")
        .collect();
    assert_eq!(requests.len(), 2, "two reports");
    assert_eq!(requests[0]["spanId"], requests[1]["spanId"], "one span id");
    let request = requests[0];
    assert_eq!(request["status"]["code"], 1);
    assert_eq!(span_attr(request, "gently.usage.output_tokens"), Some("20"));
    assert_eq!(
        span_attr(request, "gently.usage.cached_input_tokens"),
        Some("400")
    );
    assert_eq!(span_attr(request, "gently.model"), Some("gpt-test"));
    assert_eq!(span_attr(request, "gently.turn_id"), Some("t1"));
    assert!(span_attr(request, "gently.hook_payload.bytes").is_some());
    assert!(spans.iter().all(|s| s["name"] != "hook:PostModelRequest"));
    let turn = spans
        .iter()
        .find(|s| s["name"] == "turn:1")
        .expect("inferred turn");
    assert_eq!(request["parentSpanId"], turn["spanId"]);
    assert!(
        span_attr(request, "gently.tool_name").is_none(),
        "not a tool execution"
    );
}

fn transcript_line(id: &str, output: u64) -> String {
    // Claude Code 2.1.332 assistant line shape; values invented.
    serde_json::json!({
        "type": "assistant", "isSidechain": false, "timestamp": "2026-11-30T12:00:00.000Z",
        "requestId": "req_x", "sessionId": "usage-s", "uuid": format!("u-{id}-{output}"),
        "message": {"model": "claude-test-1", "id": id, "role": "assistant",
            "content": [{"type": "text", "text": "synthetic private reply"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": output,
                "cache_read_input_tokens": 100, "cache_creation_input_tokens": 50,
                "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 50}}}
    })
    .to_string()
}

fn run_claude_usage(state: &Path, payload: &str, capture_usage: bool) {
    Command::cargo_bin("gently")
        .unwrap()
        .args(["hook", "--harness", "claude"])
        .env("GENTLY_STATE_DIR", state)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_COLLECTOR_URL")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_CAPTURE_RAW_VALUES", "0")
        .env(
            "GENTLY_CAPTURE_USAGE",
            if capture_usage { "1" } else { "0" },
        )
        .write_stdin(payload)
        .assert()
        .success()
        .stdout(predicates::str::is_empty());
}

fn usage_spans(state: &Path) -> Vec<serde_json::Value> {
    queued_spans(state)
        .into_iter()
        .filter(|s| s["name"] == "model_request")
        .collect()
}

#[test]
fn claude_usage_is_read_once_per_message_from_the_transcripts() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let main = dir.path().join("main.jsonl");
    let child = dir.path().join("agent-a1.jsonl");
    std::fs::write(
        &main,
        format!(
            "{}\n{}\n{}\n",
            transcript_line("msg_1", 10),
            transcript_line("msg_1", 40),
            transcript_line("msg_2", 7)
        ),
    )
    .unwrap();
    let stop = |path: &Path| {
        format!(
            r#"{{"hook_event_name":"Stop","session_id":"usage-s","prompt_id":"p1","cwd":"/w","transcript_path":"{}","stop_hook_active":false}}"#,
            path.display()
        )
    };
    run_claude_usage(&state, &stop(&main), true);
    let first = usage_spans(&state);
    assert_eq!(first.len(), 2, "one span per message id");
    let msg1 = first
        .iter()
        .find(|s| span_attr(s, "gently.message.id") == Some("msg_1"))
        .unwrap();
    assert_eq!(span_attr(msg1, "gently.usage.output_tokens"), Some("40"));
    assert_eq!(span_attr(msg1, "gently.model"), Some("claude-test-1"));
    assert_eq!(msg1["startTimeUnixNano"], "1796040000000000000");
    let receipt = queued_spans(&state)
        .into_iter()
        .find(|s| s["name"] == "hook:Stop")
        .unwrap();
    assert!(span_attr(&receipt, "gently.usage.output_tokens").is_none());
    assert!(!queued_spans(&state)
        .iter()
        .any(|s| s.to_string().contains("synthetic private reply")));

    // Nothing new: nothing re-emitted.
    let store_path = runtime(&state).join("state.db");
    let drain = || {
        let store = Store::open(&store_path).unwrap();
        let ids: Vec<_> = store
            .outbox_take_batch(1_000)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        store.outbox_delete(&ids).unwrap();
    };
    drain();
    run_claude_usage(&state, &stop(&main), true);
    assert!(usage_spans(&state).is_empty());

    // A subagent's transcript is read at its stop, in the child's scope, and
    // caught up at the next main Stop.
    drain();
    std::fs::write(&child, format!("{}\n", transcript_line("msg_c1", 5))).unwrap();
    run_claude_usage(
        &state,
        r#"{"hook_event_name":"SubagentStart","session_id":"usage-s","prompt_id":"p1","agent_id":"a1","agent_type":"Explore"}"#,
        true,
    );
    run_claude_usage(
        &state,
        &format!(
            r#"{{"hook_event_name":"SubagentStop","session_id":"usage-s","prompt_id":"p1","agent_id":"a1","agent_type":"Explore","agent_transcript_path":"{}","stop_hook_active":false}}"#,
            child.display()
        ),
        true,
    );
    let child_spans = usage_spans(&state);
    assert_eq!(child_spans.len(), 1);
    let agent = queued_spans(&state)
        .into_iter()
        .rfind(|s| s["name"] == "agent:a1")
        .unwrap();
    assert_eq!(child_spans[0]["parentSpanId"], agent["spanId"]);
    assert_eq!(span_attr(&child_spans[0], "gently.agent_id"), Some("a1"));
    assert_eq!(
        span_attr(&child_spans[0], "gently.agent_type"),
        Some("Explore")
    );
    drain();
    let mut grown = std::fs::read_to_string(&child).unwrap();
    grown.push_str(&format!("{}\n", transcript_line("msg_c2", 6)));
    std::fs::write(&child, grown).unwrap();
    run_claude_usage(&state, &stop(&main), true);
    let caught_up = usage_spans(&state);
    assert_eq!(caught_up.len(), 1);
    assert_eq!(
        span_attr(&caught_up[0], "gently.message.id"),
        Some("msg_c2")
    );
    // Caught up after the agent closed: its id, not its type.
    assert_eq!(span_attr(&caught_up[0], "gently.agent_id"), Some("a1"));
}

#[test]
fn usage_capture_can_be_switched_off() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.jsonl");
    std::fs::write(&main, format!("{}\n", transcript_line("msg_1", 1))).unwrap();
    run_claude_usage(
        &dir.path().join("state"),
        &format!(
            r#"{{"hook_event_name":"Stop","session_id":"off","transcript_path":"{}"}}"#,
            main.display()
        ),
        false,
    );
    assert!(usage_spans(&dir.path().join("state")).is_empty());
}

/// A worker limit read from its own source, so this test follows the worker.
fn worker_limit(file: &str, name: &str) -> usize {
    let source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../worker/src")
            .join(file),
    )
    .unwrap();
    let line = source
        .lines()
        .find(|line| line.contains(&format!("{name} = ")))
        .unwrap();
    let expr = line.split('=').nth(1).unwrap().trim().trim_end_matches(';');
    expr.split('*')
        .map(|n| n.trim().parse::<usize>().unwrap())
        .product()
}

/// Every queued row must be accepted by the worker on its own: the exporter
/// can split a batch down to one row, never below.
fn assert_rows_fit_the_worker(state: &Path) -> usize {
    let max_spans = worker_limit("otlp.ts", "MAX_INGEST_SPANS");
    let max_bytes = worker_limit("http.ts", "MAX_REQUEST_BYTES");
    let store = Store::open(&runtime(state).join("state.db")).unwrap();
    let rows = store.outbox_take_batch(100_000).unwrap();
    for (_, body) in &rows {
        let envelope: serde_json::Value = serde_json::from_str(body).unwrap();
        let spans = envelope["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap()
            .len();
        assert!(
            spans <= max_spans,
            "row of {spans} spans exceeds {max_spans}"
        );
        assert!(body.len() < max_bytes, "row of {} bytes", body.len());
    }
    rows.len()
}

#[test]
fn a_session_end_settling_many_calls_queues_rows_the_worker_accepts() {
    let dir = tempfile::tempdir().unwrap();
    let common = r#""session_id":"many","cwd":"/w","transcript_path":null,"model":"m","permission_mode":"default""#;
    for call in 0..40 {
        run_hook_harness(
            dir.path(),
            "codex",
            &format!(
                r#"{{"hook_event_name":"PreToolUse",{common},"turn_id":"t{}","tool_name":"apply_patch","tool_input":{{}},"tool_use_id":"call_{call}"}}"#,
                call / 3
            ),
        );
    }
    run_hook_harness(
        dir.path(),
        "codex",
        &format!(r#"{{"hook_event_name":"SessionEnd",{common},"reason":"other"}}"#),
    );
    let settled = queued_spans(dir.path())
        .into_iter()
        .filter(|s| s["kind"] == 3 && span_attr(s, "gently.settled_by") == Some("SessionEnd"))
        .count();
    assert_eq!(settled, 40, "settled spans");
    let receipt = queued_spans(dir.path())
        .into_iter()
        .find(|s| s["name"] == "hook:SessionEnd")
        .unwrap();
    assert!(
        span_attr(&receipt, "gently.settled_by").is_none(),
        "{receipt}"
    );
    assert!(queued_spans(dir.path())
        .iter()
        .any(|s| s["name"] == "session" && s["status"]["code"] == 1));
    assert_rows_fit_the_worker(dir.path());
}

fn session_line(session: &str, id: &str, output: u64) -> String {
    transcript_line(id, output).replace(
        r#""sessionId":"usage-s""#,
        &format!(r#""sessionId":"{session}""#),
    )
}

fn claude_stop(session: &str, path: &Path) -> String {
    format!(
        r#"{{"hook_event_name":"Stop","session_id":"{session}","prompt_id":"p-{session}","cwd":"/w","transcript_path":"{}","stop_hook_active":false}}"#,
        path.display()
    )
}

fn all_usage(state: &Path) -> Vec<serde_json::Value> {
    let store = Store::open(&runtime(state).join("state.db")).unwrap();
    store
        .outbox_take_batch(100_000)
        .unwrap()
        .into_iter()
        .flat_map(|(_, body)| {
            let envelope: serde_json::Value = serde_json::from_str(&body).unwrap();
            let session = envelope["resourceSpans"][0]["resource"]["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["key"] == "gently.session_id")
                .map(|a| a["value"]["stringValue"].clone())
                .unwrap();
            envelope["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| s["name"] == "model_request")
                .map(|s| {
                    let mut s = s.clone();
                    s["resourceSession"] = session.clone();
                    s
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn a_long_turn_keeps_its_own_row_and_queues_usage_in_accepted_rows() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let main = dir.path().join("long.jsonl");
    let lines: String = (0..45)
        .map(|n| format!("{}\n", session_line("long", &format!("msg_{n}"), n)))
        .collect();
    std::fs::write(&main, lines).unwrap();
    run_claude_usage(&state, &claude_stop("long", &main), true);
    let rows = assert_rows_fit_the_worker(&state);
    assert!(rows >= 3, "event row plus usage rows: {rows}");
    run_claude_usage(&state, &claude_stop("long", &main), true);
}

#[test]
fn a_forked_transcript_does_not_count_its_copied_responses_twice() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let a = dir.path().join("a.jsonl");
    let b = dir.path().join("b.jsonl");
    let copied = format!(
        "{}\n{}\n",
        session_line("sess-a", "msg_1", 100),
        session_line("sess-a", "msg_2", 50)
    );
    std::fs::write(&a, &copied).unwrap();
    std::fs::write(
        &b,
        format!("{copied}{}\n", session_line("sess-b", "msg_3", 7)),
    )
    .unwrap();
    run_claude_usage(&state, &claude_stop("sess-a", &a), true);
    run_claude_usage(&state, &claude_stop("sess-b", &b), true);
    let usage = all_usage(&state);
    let mut ids: Vec<_> = usage
        .iter()
        .map(|s| s["spanId"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 3, "one span per response: {usage:?}");
    for span in &usage {
        let owner = if span_attr(span, "gently.message.id") == Some("msg_3") {
            "sess-b"
        } else {
            "sess-a"
        };
        assert_eq!(
            span["resourceSession"], owner,
            "credited to the line's own session"
        );
        if span_attr(span, "gently.usage.copied").is_some() {
            assert_eq!(
                span["resourceSession"], "sess-a",
                "only lines B copied from A"
            );
        }
    }
    let copies = usage
        .iter()
        .filter(|s| span_attr(s, "gently.usage.copied") == Some("true"))
        .count();
    assert_eq!(copies, 2, "B re-reads A's two responses as copies");
}

#[test]
fn a_fork_of_an_uncaptured_session_still_records_its_copied_responses() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let b = dir.path().join("b.jsonl");
    std::fs::write(
        &b,
        format!(
            "{}\n{}\n",
            session_line("never-seen", "msg_old", 9),
            session_line("sess-b", "msg_new", 1)
        ),
    )
    .unwrap();
    run_claude_usage(&state, &claude_stop("sess-b", &b), true);
    let usage = all_usage(&state);
    assert_eq!(usage.len(), 2);
    let old = usage
        .iter()
        .find(|s| span_attr(s, "gently.message.id") == Some("msg_old"))
        .unwrap();
    assert_eq!(old["resourceSession"], "never-seen");
    assert!(
        span_attr(old, "gently.turn_id").is_none(),
        "not this session's turn"
    );
    assert_eq!(span_attr(old, "gently.usage.copied"), Some("true"));
}

#[test]
fn a_replaced_transcript_is_read_from_its_start() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let path = dir.path().join("t.jsonl");
    std::fs::write(&path, format!("{}\n", session_line("rep", "msg_1", 1))).unwrap();
    run_claude_usage(&state, &claude_stop("rep", &path), true);
    all_usage(&state);
    let store = Store::open(&runtime(&state).join("state.db")).unwrap();
    let ids: Vec<_> = store
        .outbox_take_batch(1000)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    store.outbox_delete(&ids).unwrap();
    // A different file of at least the old length at the same path. Write the
    // replacement before renaming so Linux filesystems cannot immediately reuse
    // the deleted file's inode number.
    let replacement = dir.path().join("t.jsonl.replacement");
    std::fs::write(
        &replacement,
        format!(
            "{}\n{}\n",
            session_line("rep", "msg_2", 2),
            session_line("rep", "msg_3", 3)
        ),
    )
    .unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    run_claude_usage(&state, &claude_stop("rep", &path), true);
    let usage = all_usage(&state);
    let mut got: Vec<_> = usage
        .iter()
        .filter_map(|s| span_attr(s, "gently.message.id").map(str::to_string))
        .collect();
    got.sort();
    assert_eq!(got, ["msg_2", "msg_3"]);
}

#[test]
fn upgrade_catch_up_of_a_long_transcript_is_bounded_per_event_and_complete() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let path = dir.path().join("old.jsonl");
    let lines: String = (0..1_200)
        .map(|n| format!("{}\n", session_line("old", &format!("msg_{n}"), 1)))
        .collect();
    std::fs::write(&path, lines).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..10 {
        run_claude_usage(&state, &claude_stop("old", &path), true);
        let rows_before = {
            let store = Store::open(&runtime(&state).join("state.db")).unwrap();
            store.outbox_len().unwrap()
        };
        assert!(
            rows_before <= 20,
            "one event queues a bounded number of rows: {rows_before}"
        );
        for span in all_usage(&state) {
            seen.insert(span_attr(&span, "gently.message.id").unwrap().to_string());
        }
        let store = Store::open(&runtime(&state).join("state.db")).unwrap();
        let ids: Vec<_> = store
            .outbox_take_batch(100_000)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        store.outbox_delete(&ids).unwrap();
    }
    assert_eq!(seen.len(), 1_200);
}

fn run_claude_capture(state: &Path, payload: &str, raw: bool) {
    Command::cargo_bin("gently")
        .unwrap()
        .args(["hook", "--harness", "claude"])
        .env("GENTLY_STATE_DIR", state)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_COLLECTOR_URL")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_CAPTURE_RAW_VALUES", if raw { "1" } else { "0" })
        .env("GENTLY_RAW_MANIFEST", state.join("manifest.json"))
        .env("GENTLY_RAW_TRUST", state.join("trust.json"))
        .env_remove("GENTLY_RAW_IDENTITY")
        .env("GENTLY_CAPTURE_USAGE", "1")
        .write_stdin(payload)
        .assert()
        .success()
        .stdout(predicates::str::is_empty());
}

#[test]
fn a_usage_failure_never_costs_the_event_that_triggered_it() {
    for raw in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        if raw {
            enrollment(state);
        }
        let main = dir.path().join("t.jsonl");
        std::fs::write(&main, format!("{}\n", session_line("fails", "msg_1", 1))).unwrap();
        // A first event creates the store; then usage bookkeeping breaks.
        run_claude_capture(
            state,
            r#"{"hook_event_name":"SessionStart","session_id":"fails","cwd":"/w"}"#,
            raw,
        );
        rusqlite::Connection::open(runtime(state).join("state.db"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER broken_usage BEFORE INSERT ON transcript_cursors
                 BEGIN SELECT RAISE(ABORT, 'synthetic store failure'); END;",
            )
            .unwrap();
        run_claude_capture(state, &claude_stop("fails", &main), raw);
        let spans = queued_spans(state);
        assert!(
            spans.iter().any(|s| s["name"] == "hook:Stop"),
            "raw={raw}: the Stop event was lost: {spans:?}"
        );
        assert!(
            spans.iter().all(|s| s["name"] != "model_request"),
            "raw={raw}"
        );
        let store = Store::open(&runtime(state).join("state.db")).unwrap();
        assert!(store
            .transcript_cursor(&main.display().to_string())
            .unwrap()
            .is_none());
    }
}

/// Unix nanoseconds now, from the same clock the hook uses.
fn wall_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` for Unix nanoseconds (Hinnant's civil date).
fn rfc3339(nanos: u64) -> String {
    let secs = (nanos / 1_000_000_000) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        nanos / 1_000_000 % 1_000
    )
}

fn timed_line(session: &str, id: &str, at: u64) -> String {
    session_line(session, id, 1).replace(
        r#""timestamp":"2026-11-30T12:00:00.000Z""#,
        &format!(r#""timestamp":"{}""#, rfc3339(at)),
    )
}

fn prompt(state: &Path, session: &str, prompt_id: &str) -> u64 {
    run_claude_usage(
        state,
        &format!(
            r#"{{"hook_event_name":"UserPromptSubmit","session_id":"{session}","prompt_id":"{prompt_id}","cwd":"/w","prompt":"synthetic"}}"#
        ),
        true,
    );
    let after = wall_nanos();
    std::thread::sleep(std::time::Duration::from_millis(5));
    after
}

fn stop(state: &Path, session: &str, prompt_id: &str, path: &Path) {
    run_claude_usage(
        state,
        &format!(
            r#"{{"hook_event_name":"Stop","session_id":"{session}","prompt_id":"{prompt_id}","cwd":"/w","transcript_path":"{}","stop_hook_active":false}}"#,
            path.display()
        ),
        true,
    );
}

fn turn_of(usage: &[serde_json::Value], message: &str) -> Option<String> {
    usage
        .iter()
        .rfind(|s| span_attr(s, "gently.message.id") == Some(message))
        .and_then(|s| span_attr(s, "gently.turn_id").map(str::to_string))
}

#[test]
fn the_first_turn_of_a_session_gets_its_usage() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let path = dir.path().join("t.jsonl");
    let t1 = prompt(&state, "first", "pa1");
    std::fs::write(
        &path,
        format!(
            "{}\n{}\n",
            timed_line("first", "m1", t1 + 1),
            timed_line("first", "m2", t1 + 2)
        ),
    )
    .unwrap();
    stop(&state, "first", "pa1", &path);
    let usage = all_usage(&state);
    assert_eq!(turn_of(&usage, "m1").as_deref(), Some("pa1"));
    assert_eq!(turn_of(&usage, "m2").as_deref(), Some("pa1"));
}

#[test]
fn a_turn_longer_than_one_read_keeps_all_its_responses() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let path = dir.path().join("t.jsonl");
    let t1 = prompt(&state, "long", "c1");
    std::fs::write(&path, format!("{}\n", timed_line("long", "first", t1 + 1))).unwrap();
    stop(&state, "long", "c1", &path);
    let t2 = prompt(&state, "long", "c2");
    let mut text = std::fs::read_to_string(&path).unwrap();
    for n in 0..300 {
        text.push_str(&format!(
            "{}\n",
            timed_line("long", &format!("c2-{n}"), t2 + 1 + n)
        ));
    }
    std::fs::write(&path, &text).unwrap();
    stop(&state, "long", "c2", &path);
    let t3 = prompt(&state, "long", "c3");
    text.push_str(&format!("{}\n", timed_line("long", "c3-0", t3 + 1)));
    std::fs::write(&path, &text).unwrap();
    stop(&state, "long", "c3", &path);
    let usage = all_usage(&state);
    for n in 0..300 {
        assert_eq!(
            turn_of(&usage, &format!("c2-{n}")).as_deref(),
            Some("c2"),
            "c2-{n}"
        );
    }
    assert_eq!(turn_of(&usage, "c3-0").as_deref(), Some("c3"));
}

#[test]
fn catch_up_of_history_before_any_known_turn_carries_no_turn() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let path = dir.path().join("t.jsonl");
    let old = wall_nanos() - 3 * 3_600_000_000_000;
    let mut text: String = (0..600)
        .map(|n| format!("{}\n", timed_line("hist", &format!("old-{n}"), old + n)))
        .collect();
    std::fs::write(&path, &text).unwrap();
    let t1 = prompt(&state, "hist", "now-1");
    text.push_str(&format!("{}\n", timed_line("hist", "new-0", t1 + 1)));
    std::fs::write(&path, &text).unwrap();
    for _ in 0..4 {
        stop(&state, "hist", "now-1", &path);
    }
    let usage = all_usage(&state);
    for n in [0, 255, 256, 599] {
        assert_eq!(turn_of(&usage, &format!("old-{n}")), None, "old-{n}");
    }
    assert_eq!(turn_of(&usage, "new-0").as_deref(), Some("now-1"));
}

#[test]
fn a_subagents_lines_take_the_turn_they_ran_in() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let main = dir.path().join("main.jsonl");
    let child = dir.path().join("agent-x.jsonl");
    let t1 = prompt(&state, "sub", "s1");
    run_claude_usage(
        &state,
        r#"{"hook_event_name":"SubagentStart","session_id":"sub","prompt_id":"s1","agent_id":"x","agent_type":"Explore"}"#,
        true,
    );
    std::fs::write(
        &child,
        format!("{}\n", timed_line("sub", "child-1", t1 + 1)),
    )
    .unwrap();
    std::fs::write(&main, "").unwrap();
    let t2 = prompt(&state, "sub", "s2");
    run_claude_usage(
        &state,
        &format!(
            r#"{{"hook_event_name":"SubagentStop","session_id":"sub","prompt_id":"s2","agent_id":"x","agent_type":"Explore","agent_transcript_path":"{}"}}"#,
            child.display()
        ),
        true,
    );
    let mut late = std::fs::read_to_string(&child).unwrap();
    late.push_str(&format!("{}\n", timed_line("sub", "child-2", t2 + 1)));
    std::fs::write(&child, late).unwrap();
    stop(&state, "sub", "s2", &main);
    let usage = all_usage(&state);
    assert_eq!(turn_of(&usage, "child-1").as_deref(), Some("s1"));
    assert_eq!(turn_of(&usage, "child-2").as_deref(), Some("s2"));
}

#[test]
fn a_subagents_late_lines_keep_its_agent_type() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let main = dir.path().join("main.jsonl");
    let child = dir.path().join("agent-y.jsonl");
    std::fs::write(&main, "").unwrap();
    let t1 = prompt(&state, "late", "l1");
    run_claude_usage(
        &state,
        r#"{"hook_event_name":"SubagentStart","session_id":"late","prompt_id":"l1","agent_id":"y","agent_type":"Explore"}"#,
        true,
    );
    std::fs::write(&child, format!("{}\n", timed_line("late", "early", t1 + 1))).unwrap();
    run_claude_usage(
        &state,
        &format!(
            r#"{{"hook_event_name":"SubagentStop","session_id":"late","prompt_id":"l1","agent_id":"y","agent_type":"Explore","agent_transcript_path":"{}"}}"#,
            child.display()
        ),
        true,
    );
    let mut text = std::fs::read_to_string(&child).unwrap();
    text.push_str(&format!("{}\n", timed_line("late", "after-stop", t1 + 2)));
    std::fs::write(&child, text).unwrap();
    stop(&state, "late", "l1", &main);
    let usage = all_usage(&state);
    for message in ["early", "after-stop"] {
        let span = usage
            .iter()
            .rfind(|s| span_attr(s, "gently.message.id") == Some(message))
            .unwrap();
        assert_eq!(span_attr(span, "gently.agent_id"), Some("y"), "{message}");
        assert_eq!(
            span_attr(span, "gently.agent_type"),
            Some("Explore"),
            "{message}"
        );
    }
}

fn stop_with_usage_env(state: &Path, path: &Path, env: Option<&str>) {
    let mut command = Command::cargo_bin("gently").unwrap();
    command
        .args(["hook", "--harness", "claude"])
        .env("GENTLY_STATE_DIR", state)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_COLLECTOR_URL")
        .env_remove("GENTLY_TOKEN")
        .env("GENTLY_CAPTURE_RAW_VALUES", "0")
        .env_remove("GENTLY_CAPTURE_USAGE");
    if let Some(value) = env {
        command.env("GENTLY_CAPTURE_USAGE", value);
    }
    command
        .write_stdin(claude_stop("opt", path))
        .assert()
        .success()
        .stdout(predicates::str::is_empty());
}

#[test]
fn transcripts_are_read_only_when_the_owner_opted_in() {
    let cases: [(Option<&str>, Option<&str>, bool); 5] = [
        (None, None, false),
        (Some("capture_usage = true\n"), None, true),
        (Some("capture_usage = true\n"), Some("0"), false),
        (Some("capture_usage = false\n"), Some("1"), true),
        (None, Some("1"), true),
    ];
    for (file, env, reads) in cases {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        if let Some(file) = file {
            std::fs::write(state.join("config.toml"), file).unwrap();
        }
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, format!("{}\n", session_line("opt", "msg_1", 1))).unwrap();
        stop_with_usage_env(&state, &path, env);
        assert_eq!(
            !usage_spans(&state).is_empty(),
            reads,
            "file {file:?}, env {env:?}"
        );
    }
}

#[test]
fn status_says_how_to_turn_usage_capture_on() {
    let dir = tempfile::tempdir().unwrap();
    let status = |env: Option<&str>| {
        let mut command = Command::cargo_bin("gently").unwrap();
        command
            .arg("status")
            .env("GENTLY_STATE_DIR", dir.path())
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env_remove("GENTLY_COLLECTOR_URL")
            .env_remove("GENTLY_TOKEN")
            .env_remove("GENTLY_CAPTURE_USAGE");
        if let Some(value) = env {
            command.env("GENTLY_CAPTURE_USAGE", value);
        }
        String::from_utf8(command.assert().success().get_output().stdout.clone()).unwrap()
    };
    let off = status(None);
    assert!(
        off.contains("usage_capture") && off.contains("capture_usage = true"),
        "{off}"
    );
    assert!(status(Some("1")).contains("on (Claude and Antigravity transcripts"));
}

#[test]
fn antigravity_transcript_assistant_continuation_and_deduped_receipt_refs() {
    let dir = tempfile::tempdir().unwrap();
    let identity = enrollment(dir.path());
    let transcript = dir.path().join("transcript.jsonl");
    let full_transcript = dir.path().join("transcript_full.jsonl");

    // Write Turn 1 transcript before Turn 1 Stop, then append Turn 2 before Turn 2 hooks.
    let turn1_compact = [
        serde_json::json!({"type":"USER_INPUT","step_index":10,"content":"Explain SQLite schema v4"}),
        serde_json::json!({"type":"PLANNER_RESPONSE","step_index":11,"content":"Truncated","truncated_fields":["content"]}),
    ]
    .iter()
    .map(serde_json::Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    let full_lines = [
        serde_json::json!({"type":"PLANNER_RESPONSE","step_index":11,"content":"SQLite schema v4 adds semantic_watermarks cleanly."}),
    ]
    .iter()
    .map(serde_json::Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&transcript, format!("{turn1_compact}\n")).unwrap();
    std::fs::write(&full_transcript, format!("{full_lines}\n")).unwrap();

    let tp = transcript.display().to_string();
    let run_agy = |payload: serde_json::Value| {
        Command::cargo_bin("gently")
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
            .write_stdin(payload.to_string())
            .assert()
            .success()
            .stdout(predicates::str::is_empty());
    };

    run_agy(
        serde_json::json!({"hookEventName":"SessionStart","conversationId":"ag-tr","rootConversationId":"ag-tr","cwd":"/workspace/demo","transcriptPath":tp}),
    );
    // Turn 1: real USER_INPUT at step 10 -> initialNumSteps = 11 -> keeps prompt
    run_agy(
        serde_json::json!({"hookEventName":"PreInvocation","conversationId":"ag-tr","rootConversationId":"ag-tr","invocationNum":0,"initialNumSteps":11,"transcriptPath":tp,"lastUserInput":"Explain SQLite schema v4"}),
    );
    run_agy(
        serde_json::json!({"hookEventName":"PreToolUse","conversationId":"ag-tr","rootConversationId":"ag-tr","stepIdx":11,"toolCall":{"id":"call_1","name":"run_command","args":{"CommandLine":"echo ok"}}}),
    );
    run_agy(
        serde_json::json!({"hookEventName":"PostToolUse","conversationId":"ag-tr","rootConversationId":"ag-tr","stepIdx":11,"error":"","result":"ok","toolCall":{"id":"call_1","name":"run_command","args":{"CommandLine":"echo ok"}}}),
    );
    run_agy(
        serde_json::json!({"hookEventName":"Stop","conversationId":"ag-tr","rootConversationId":"ag-tr","executionNum":0,"terminationReason":"NO_TOOL_CALL","error":"","transcriptPath":tp}),
    );

    // Append Turn 2 entries (SYSTEM_MESSAGE at step 20 -> continuation wakeup).
    let turn2_compact = [
        serde_json::json!({"type":"SYSTEM_MESSAGE","step_index":20,"content":"Background job finished"}),
        serde_json::json!({"type":"PLANNER_RESPONSE","step_index":21,"content":"Background task status reported cleanly."}),
    ]
    .iter()
    .map(serde_json::Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(&transcript, format!("{turn1_compact}\n{turn2_compact}\n")).unwrap();
    run_agy(
        serde_json::json!({"hookEventName":"PreInvocation","conversationId":"ag-tr","rootConversationId":"ag-tr","invocationNum":0,"initialNumSteps":21,"transcriptPath":tp,"lastUserInput":"Explain SQLite schema v4"}),
    );
    run_agy(
        serde_json::json!({"hookEventName":"Stop","conversationId":"ag-tr","rootConversationId":"ag-tr","executionNum":0,"terminationReason":"NO_TOOL_CALL","error":"","transcriptPath":tp}),
    );

    let spans = queued_spans(dir.path());
    let turn1_close = spans
        .iter()
        .rfind(|s| s["name"] == "turn:1" && span_attr(s, "gently.event") == Some("Stop"))
        .unwrap();
    assert_eq!(span_attr(turn1_close, "gently.prompt.bytes"), Some("24"));
    assert!(span_attr(turn1_close, "gently.prompt.raw_ref").is_some());
    assert!(span_attr(turn1_close, "gently.assistant.bytes").is_some());
    let t1_assistant_ref = span_attr(turn1_close, "gently.assistant.raw_ref").unwrap();

    // Continuation turn 2 suppresses stale lastUserInput while capturing wakeup reply.
    let turn2_close = spans
        .iter()
        .rfind(|s| s["name"] == "turn:2" && span_attr(s, "gently.event") == Some("Stop"))
        .unwrap();
    assert_eq!(
        span_attr(turn2_close, "gently.turn_trigger"),
        Some("continuation")
    );
    assert_eq!(span_attr(turn2_close, "gently.prompt.bytes"), None);
    assert_eq!(span_attr(turn2_close, "gently.prompt.raw_ref"), None);
    assert!(span_attr(turn2_close, "gently.assistant.raw_ref").is_some());

    // Canonical receipts keep hook_payload.raw_ref without duplicating semantic raw_refs.
    for receipt_name in [
        "hook:PreInvocation",
        "hook:PreToolUse",
        "hook:PostToolUse",
        "hook:Stop",
    ] {
        let receipt = spans.iter().find(|s| s["name"] == receipt_name).unwrap();
        assert!(
            span_attr(receipt, "gently.hook_payload.raw_ref").is_some(),
            "{receipt_name} missing hook_payload.raw_ref"
        );
        for dup_key in [
            "gently.prompt.raw_ref",
            "gently.assistant.raw_ref",
            "gently.tool_input.raw_ref",
            "gently.tool_response.raw_ref",
        ] {
            assert_eq!(
                span_attr(receipt, dup_key),
                None,
                "{receipt_name} duplicated {dup_key}"
            );
        }
    }

    // Decrypt turn:1 assistant raw object and verify full untruncated content.
    let db = rusqlite::Connection::open(runtime(dir.path()).join("state.db")).unwrap();
    let obj_json: String = db
        .query_row(
            "SELECT object_json FROM raw_objects WHERE tenant_id='personal' AND raw_ref=?1",
            [t1_assistant_ref],
            |r| r.get(0),
        )
        .unwrap();
    let obj: gently_raw::RawObject = serde_json::from_str(&obj_json).unwrap();
    let opened = gently_raw::open(
        &obj,
        &obj.context,
        &ReaderIdentities::from_native(vec![identity]),
    )
    .unwrap();
    assert_eq!(
        opened.fields["gently.assistant"],
        "SQLite schema v4 adds semantic_watermarks cleanly."
    );

    // Metadata-only mode (GENTLY_CAPTURE_RAW_VALUES=0) MUST NOT read Antigravity transcripts.
    let meta_dir = tempfile::tempdir().unwrap();
    Command::cargo_bin("gently")
        .unwrap()
        .args(["hook", "--harness", "antigravity"])
        .env("GENTLY_STATE_DIR", meta_dir.path())
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env("GENTLY_CAPTURE_RAW_VALUES", "0")
        .env_remove("GENTLY_TOKEN")
        .env_remove("GENTLY_COLLECTOR_URL")
        .write_stdin(
            serde_json::json!({
                "hookEventName": "Stop",
                "conversationId": "ag-meta-only",
                "rootConversationId": "ag-meta-only",
                "executionNum": 0,
                "terminationReason": "NO_TOOL_CALL",
                "error": "",
                "transcriptPath": tp,
            })
            .to_string(),
        )
        .assert()
        .success()
        .stdout(predicates::str::is_empty());
    let meta_spans = queued_spans(meta_dir.path());
    let stop_turn = meta_spans
        .iter()
        .find(|s| s["name"] == "turn:0")
        .expect("turn:0 close span");
    assert_eq!(span_attr(stop_turn, "gently.assistant.bytes"), None);
    assert_eq!(span_attr(stop_turn, "gently.assistant.raw_ref"), None);
}

#[test]
fn strict_capture_refuses_metadata_fallback_when_sealing_fails() {
    use gently_raw::enrollment::issue_workspace;
    use gently_raw::OwnerKey;

    let dir = tempfile::tempdir().unwrap();
    let owner = OwnerKey::generate();
    let identity = gently_raw::generate_device_identity();
    let enrollment = issue_workspace(
        &owner,
        &[identity.to_public().to_string()],
        "personal",
        4_102_444_800,
    )
    .unwrap();
    let rt = runtime(dir.path());
    std::fs::create_dir_all(&rt).unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "capture_raw_values = true\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("raw-manifest.json"),
        serde_json::to_vec(&enrollment.manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("raw-trust.json"),
        serde_json::to_vec(&enrollment.trust).unwrap(),
    )
    .unwrap();

    // 5 MiB prompt duplicates into gently.hook_payload + gently.prompt (~10 MiB > 8 MiB chunked limit),
    // forcing `seal_chunked` to fail with Oversized. Strict `gently capture` must fail WITHOUT
    // committing any fallback metadata outbox row or lifecycle state.
    let huge_prompt = "x".repeat(5 * 1024 * 1024);
    let payload = serde_json::json!({
        "hook_event_name": "UserPromptSubmit",
        "session_id": "strict-fail-session",
        "cwd": "/workspace/gently",
        "prompt": huge_prompt,
    });
    Command::cargo_bin("gently")
        .unwrap()
        .args(["capture", "--harness", "claude", "--json"])
        .env("GENTLY_STATE_DIR", dir.path())
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env_remove("GENTLY_TOKEN")
        .env_remove("GENTLY_COLLECTOR_URL")
        .write_stdin(payload.to_string())
        .assert()
        .failure();

    let store = Store::open(&rt.join("state.db")).unwrap();
    assert_eq!(store.outbox_len().unwrap(), 0);
    assert_eq!(store.raw_objects_len().unwrap(), 0);
}

#[test]
fn antigravity_usage_capture_reads_planner_checkpoint_and_subagents_incrementally() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let state_off = dir.path().join("state-off");
    let state_on = dir.path().join("state-on");
    std::fs::create_dir_all(&state_off).unwrap();
    std::fs::create_dir_all(&state_on).unwrap();

    let root_tr = dir.path().join("root-transcript.jsonl");
    let child_tr = dir.path().join("child-transcript.jsonl");
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Format current UTC second so PreInvocation (at `now_nanos`) and the
    // second-precision `created_at` fall in the same wall-clock second.
    let utc_iso = |secs: u64| {
        // Use chrono-free civil conversion via python/rust? Simple known epoch:
        // Or record turn start via PreInvocation and place created_at at `now_secs + 1`?
        // Using `now_secs` directly tests same-second tolerance too!
        let days = (secs / 86_400) as i64;
        let rem = secs % 86_400;
        let hour = rem / 3_600;
        let min = (rem % 3_600) / 60;
        let sec = rem % 60;
        // Civil date from days since 1970-01-01 (Howard Hinnant).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = y + i64::from(m <= 2);
        format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
    };

    let planner1 = serde_json::json!({
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": utc_iso(now_secs),
        "model": "gemini-4-neon-high",
        "input_tokens": 12_618,
        "cache_read_tokens": 0,
        "output_tokens": 229,
        "content": "synthetic private reply",
        "thinking": "synthetic private thinking"
    });
    std::fs::write(&root_tr, format!("{planner1}\n")).unwrap();

    let run = |state: &Path, payload: serde_json::Value, capture_usage: bool| {
        Command::cargo_bin("gently")
            .unwrap()
            .args(["hook", "--harness", "antigravity"])
            .env("GENTLY_STATE_DIR", state)
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env("GENTLY_CAPTURE_USAGE", if capture_usage { "1" } else { "0" })
            .env_remove("GENTLY_TOKEN")
            .env_remove("GENTLY_COLLECTOR_URL")
            .write_stdin(payload.to_string())
            .assert()
            .success()
            .stdout(predicates::str::is_empty());
    };

    // With capture_usage = false, Stop emits zero model_request spans.
    run(
        &state_off,
        serde_json::json!({
            "hookEventName": "Stop",
            "conversationId": "ag-root",
            "rootConversationId": "ag-root",
            "cwd": "/workspace/demo",
            "transcriptPath": root_tr.display().to_string(),
            "terminationReason": "NO_TOOL_CALL"
        }),
        false,
    );
    assert!(usage_spans(&state_off).is_empty());

    // With capture_usage = true: open root turn, read on PostInvocation, append
    // CHECKPOINT + subagent step, verify incremental reads and root Stop catchup.
    run(
        &state_on,
        serde_json::json!({
            "hookEventName": "PreInvocation",
            "conversationId": "ag-root",
            "rootConversationId": "ag-root",
            "invocationNum": 0,
            "cwd": "/workspace/demo",
            "transcriptPath": root_tr.display().to_string(),
            "modelName": "gemini-4-neon-high"
        }),
        true,
    );
    run(
        &state_on,
        serde_json::json!({
            "hookEventName": "PostInvocation",
            "conversationId": "ag-root",
            "rootConversationId": "ag-root",
            "invocationNum": 0,
            "cwd": "/workspace/demo",
            "transcriptPath": root_tr.display().to_string(),
            "modelName": "gemini-4-neon-high"
        }),
        true,
    );
    assert_eq!(usage_spans(&state_on).len(), 1);

    // Subagent runs a turn and stops, then writes a late line caught by root Stop.
    let child_p1 = serde_json::json!({
        "step_index": 1,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "created_at": utc_iso(now_secs + 1),
        "model": "gemini-flash-worker-agy",
        "input_tokens": 400,
        "cache_read_tokens": 1_000,
        "output_tokens": 60,
        "content": "synthetic child reply"
    });
    std::fs::write(&child_tr, format!("{child_p1}\n")).unwrap();
    run(
        &state_on,
        serde_json::json!({
            "hookEventName": "PreInvocation",
            "conversationId": "ag-child",
            "rootConversationId": "ag-root",
            "invocationNum": 0,
            "cwd": "/workspace/demo",
            "transcriptPath": child_tr.display().to_string(),
            "modelName": "gemini-flash-worker-agy"
        }),
        true,
    );
    run(
        &state_on,
        serde_json::json!({
            "hookEventName": "Stop",
            "conversationId": "ag-child",
            "rootConversationId": "ag-root",
            "cwd": "/workspace/demo",
            "transcriptPath": child_tr.display().to_string(),
            "modelName": "gemini-flash-worker-agy",
            "terminationReason": "NO_TOOL_CALL"
        }),
        true,
    );

    // Append CHECKPOINT to root transcript and a late response to child transcript.
    let cp = serde_json::json!({
        "step_index": 4,
        "source": "SYSTEM",
        "type": "CHECKPOINT",
        "status": "DONE",
        "created_at": utc_iso(now_secs + 2),
        "input_tokens": 3_000,
        "cache_read_tokens": 12_847,
        "output_tokens": 500,
        "content": "synthetic checkpoint summary"
    });
    let child_p2 = serde_json::json!({
        "step_index": 3,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "ERROR",
        "created_at": utc_iso(now_secs + 2),
        "model": "gemini-flash-worker-agy",
        "input_tokens": 100,
        "cache_read_tokens": 1_400,
        "output_tokens": 15,
        "error": "synthetic secret error"
    });
    // A child checkpoint caught up by root Stop must NOT inherit root's modelName
    // when it is the first line after the child cursor (we write it before child_p2
    // so `last_model` is None in the child batch).
    let child_cp = serde_json::json!({
        "step_index": 2,
        "source": "SYSTEM",
        "type": "CHECKPOINT",
        "status": "DONE",
        "created_at": utc_iso(now_secs + 2),
        "input_tokens": 200,
        "cache_read_tokens": 1_000,
        "output_tokens": 40,
        "content": "synthetic child checkpoint"
    });
    std::fs::OpenOptions::new()
        .append(true)
        .open(&root_tr)
        .unwrap()
        .write_all(format!("{cp}\n").as_bytes())
        .unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&child_tr)
        .unwrap()
        .write_all(format!("{child_cp}\n{child_p2}\n").as_bytes())
        .unwrap();

    run(
        &state_on,
        serde_json::json!({
            "hookEventName": "Stop",
            "conversationId": "ag-root",
            "rootConversationId": "ag-root",
            "cwd": "/workspace/demo",
            "transcriptPath": root_tr.display().to_string(),
            "modelName": "gemini-4-neon-high",
            "terminationReason": "NO_TOOL_CALL"
        }),
        true,
    );

    let spans = usage_spans(&state_on);
    assert_eq!(
        spans.len(),
        5,
        "step 1 + child 1 + checkpoint 4 + late child cp 2 + late child 3"
    );
    let attr = |span: &serde_json::Value, key: &str| -> Option<String> {
        span["attributes"].as_array()?.iter().find_map(|kv| {
            (kv["key"].as_str() == Some(key))
                .then(|| kv["value"]["stringValue"].as_str().map(str::to_owned))
                .flatten()
        })
    };
    let by_id = |id: &str| {
        spans
            .iter()
            .find(|s| attr(s, "gently.response_id").as_deref() == Some(id))
            .unwrap_or_else(|| panic!("missing span {id} in {spans:?}"))
    };

    let s1 = by_id("ag:ag-root:1");
    assert_eq!(attr(s1, "gently.model").as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(attr(s1, "gently.turn_id").as_deref(), Some("turn:1"));
    assert_eq!(attr(s1, "gently.usage.input_tokens").as_deref(), Some("12618"));
    assert_eq!(
        attr(s1, "gently.usage.cache_read_input_tokens").as_deref(),
        Some("0")
    );
    assert_eq!(attr(s1, "gently.usage.output_tokens").as_deref(), Some("229"));

    let s_cp = by_id("ag:ag-root:4");
    assert_eq!(attr(s_cp, "gently.request_kind").as_deref(), Some("compaction"));
    assert_eq!(attr(s_cp, "gently.model").as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(attr(s_cp, "gently.turn_id").as_deref(), Some("turn:1"));

    let c1 = by_id("ag:ag-child:1");
    assert_eq!(attr(c1, "gently.agent_id").as_deref(), Some("ag-child"));
    assert_eq!(attr(c1, "gently.turn_id").as_deref(), Some("agent:ag-child:turn:1"));

    let c_cp = by_id("ag:ag-child:2");
    assert_eq!(attr(c_cp, "gently.agent_id").as_deref(), Some("ag-child"));
    assert_eq!(
        attr(c_cp, "gently.request_kind").as_deref(),
        Some("compaction")
    );
    assert_eq!(
        attr(c_cp, "gently.model"),
        None,
        "root Stop catch-up must not stamp root's model onto a child checkpoint"
    );

    let c2 = by_id("ag:ag-child:3");
    assert_eq!(attr(c2, "gently.agent_id").as_deref(), Some("ag-child"));
    assert_eq!(c2["status"]["code"].as_u64(), Some(2));

    let serialized = serde_json::to_string(&spans).unwrap();
    assert!(!serialized.contains("synthetic"));
}

#[test]
fn claude_root_stop_discovers_untracked_subagents_and_prunes_deleted_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let proj = dir.path().join("proj");
    let subagents = proj.join("sess-disc").join("subagents");
    let wf_run = subagents.join("workflows").join("run-1");
    std::fs::create_dir_all(&wf_run).unwrap();

    let main_tr = proj.join("sess-disc.jsonl");
    let direct_tr = subagents.join("agent-a11111111.jsonl");
    let direct_meta = subagents.join("agent-a11111111.meta.json");
    let wf_tr = wf_run.join("agent-a22222222.jsonl");

    std::fs::write(
        &main_tr,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "assistant",
                "sessionId": "sess-disc",
                "timestamp": "2026-04-01T12:00:01Z",
                "message": {
                    "id": "msg_main_1",
                    "model": "claude-sonnet-4-6",
                    "usage": {"input_tokens": 100, "output_tokens": 20}
                }
            })
        ),
    )
    .unwrap();
    std::fs::write(
        &direct_tr,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "assistant",
                "sessionId": "sess-disc",
                "timestamp": "2026-04-01T12:00:02Z",
                "message": {
                    "id": "msg_sub_direct",
                    "model": "claude-sonnet-4-6",
                    "usage": {"input_tokens": 200, "output_tokens": 30}
                }
            })
        ),
    )
    .unwrap();
    std::fs::write(&direct_meta, r#"{"agentType":"Explore"}"#).unwrap();
    std::fs::write(
        &wf_tr,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "assistant",
                "sessionId": "sess-disc",
                "timestamp": "2026-04-01T12:00:03Z",
                "message": {
                    "id": "msg_sub_wf",
                    "model": "claude-haiku-4-5",
                    "usage": {"input_tokens": 50, "output_tokens": 10}
                }
            })
        ),
    )
    .unwrap();

    let run = |payload: serde_json::Value| {
        Command::cargo_bin("gently")
            .unwrap()
            .args(["hook", "--harness", "claude"])
            .env("GENTLY_STATE_DIR", &state)
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env("GENTLY_CAPTURE_USAGE", "1")
            .env_remove("GENTLY_TOKEN")
            .env_remove("GENTLY_COLLECTOR_URL")
            .write_stdin(payload.to_string())
            .assert()
            .success();
    };

    // No SubagentStop ever fires; root Stop alone must discover both sibling subagents.
    run(serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": "sess-disc",
        "cwd": "/w",
        "transcript_path": main_tr.display().to_string()
    }));

    let spans = usage_spans(&state);
    let attr = |span: &serde_json::Value, key: &str| -> Option<String> {
        span["attributes"].as_array()?.iter().find_map(|kv| {
            (kv["key"].as_str() == Some(key))
                .then(|| kv["value"]["stringValue"].as_str().map(str::to_owned))
                .flatten()
        })
    };
    let by_id = |id: &str| {
        spans
            .iter()
            .find(|s| attr(s, "gently.message.id").as_deref() == Some(id))
            .unwrap_or_else(|| panic!("missing span {id} in {spans:?}"))
    };
    let sub1 = by_id("msg_sub_direct");
    assert_eq!(attr(sub1, "gently.agent_id").as_deref(), Some("a11111111"));
    assert_eq!(attr(sub1, "gently.agent_type").as_deref(), Some("Explore"));
    let sub2 = by_id("msg_sub_wf");
    assert_eq!(attr(sub2, "gently.agent_id").as_deref(), Some("a22222222"));

    // Verify both subagent cursors are stored, then remove direct_tr and trigger another Stop.
    let db_path = state
        .join("tenants")
        .join("personal")
        .join("devices")
        .join("capture-host")
        .join("state.db");
    let store = gently_store::Store::open(&db_path).unwrap();
    assert_eq!(store.agent_transcripts("sess-disc").unwrap().len(), 2);

    std::fs::remove_file(&direct_tr).unwrap();
    run(serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": "sess-disc",
        "cwd": "/w",
        "transcript_path": main_tr.display().to_string()
    }));

    // The deleted subagent's stale cursor must be pruned cleanly.
    let remaining = store.agent_transcripts("sess-disc").unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].agent_id.as_deref(), Some("a22222222"));
}

#[test]
fn antigravity_live_subagent_enriches_agent_type_and_nested_parent_from_summaries_db() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let surface = dir.path().join("antigravity-cli");
    let leaf_logs = surface
        .join("brain")
        .join("leaf-conv")
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&leaf_logs).unwrap();

    // Seed conversation_summaries.db with nested hierarchy: root -> mid -> leaf.
    let db_path = surface.join("conversation_summaries.db");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            parent_conversation_id TEXT,
            agent_name TEXT
        );
        INSERT INTO conversation_summaries VALUES ('root-conv', NULL, '');
        INSERT INTO conversation_summaries VALUES ('mid-conv', 'root-conv', 'teamwork_orchestrator');
        INSERT INTO conversation_summaries VALUES ('leaf-conv', 'mid-conv', 'research');",
    )
    .unwrap();
    drop(conn);

    let leaf_tr = leaf_logs.join("transcript.jsonl");
    std::fs::write(
        &leaf_tr,
        format!(
            "{}\n",
            serde_json::json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-04-01T12:00:05Z",
                "model": "gemini-4-neon-high",
                "input_tokens": 500,
                "cache_read_tokens": 1000,
                "output_tokens": 75
            })
        ),
    )
    .unwrap();

    let run = |payload: serde_json::Value| {
        Command::cargo_bin("gently")
            .unwrap()
            .args(["hook", "--harness", "antigravity"])
            .env("GENTLY_STATE_DIR", &state)
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env("GENTLY_CAPTURE_USAGE", "1")
            .env_remove("GENTLY_TOKEN")
            .env_remove("GENTLY_COLLECTOR_URL")
            .write_stdin(payload.to_string())
            .assert()
            .success();
    };

    // Hook payloads omit agentName and parentConversationId (real Antigravity behavior).
    run(serde_json::json!({
        "hookEventName": "SessionStart",
        "conversationId": "leaf-conv",
        "rootConversationId": "root-conv",
        "cwd": "/w",
        "transcriptPath": leaf_tr.display().to_string()
    }));
    run(serde_json::json!({
        "hookEventName": "Stop",
        "conversationId": "leaf-conv",
        "rootConversationId": "root-conv",
        "cwd": "/w",
        "transcriptPath": leaf_tr.display().to_string(),
        "terminationReason": "NO_TOOL_CALL"
    }));

    let db = state
        .join("tenants")
        .join("personal")
        .join("devices")
        .join("capture-host")
        .join("state.db");
    let store = gently_store::Store::open(&db).unwrap();
    let all_spans: Vec<serde_json::Value> = store
        .outbox_take_batch(100)
        .unwrap()
        .into_iter()
        .flat_map(|(_, row)| {
            let v: serde_json::Value = serde_json::from_str(&row).unwrap();
            v["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    let attr = |span: &serde_json::Value, key: &str| -> Option<String> {
        span["attributes"].as_array()?.iter().find_map(|kv| {
            (kv["key"].as_str() == Some(key))
                .then(|| kv["value"]["stringValue"].as_str().map(str::to_owned))
                .flatten()
        })
    };

    let expected_parent = gently_core::SpanId::derive("root-conv", "agent:mid-conv").to_hex();
    let agent_span = all_spans
        .iter()
        .find(|s| s["name"] == "agent:leaf-conv")
        .expect("agent:leaf-conv span");
    assert_eq!(
        agent_span["parentSpanId"].as_str(),
        Some(expected_parent.as_str()),
        "nested subagent should parent under agent:mid-conv"
    );
    assert_eq!(attr(agent_span, "gently.agent_type").as_deref(), Some("research"));

    let usage_span = all_spans
        .iter()
        .find(|s| s["name"] == "model_request")
        .expect("model_request usage span");
    assert_eq!(attr(usage_span, "gently.agent_id").as_deref(), Some("leaf-conv"));
    assert_eq!(attr(usage_span, "gently.agent_type").as_deref(), Some("research"));
}

#[test]
fn claude_subagent_stop_catches_up_trailing_main_transcript_response() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let main_tr = dir.path().join("sess-trail.jsonl");
    let sub_tr = dir.path().join("agent-sub1.jsonl");
    std::fs::write(
        &main_tr,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "assistant",
                "sessionId": "sess-trail",
                "timestamp": "2026-04-01T12:00:01Z",
                "message": {
                    "id": "msg_before_stop",
                    "model": "claude-sonnet-4-6",
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                }
            })
        ),
    )
    .unwrap();
    std::fs::write(&sub_tr, "").unwrap();

    let run = |payload: serde_json::Value| {
        Command::cargo_bin("gently")
            .unwrap()
            .args(["hook", "--harness", "claude"])
            .env("GENTLY_STATE_DIR", &state)
            .env("GENTLY_TENANT_ID", "personal")
            .env("GENTLY_DEVICE_ID", "capture-host")
            .env("GENTLY_CAPTURE_USAGE", "1")
            .env_remove("GENTLY_TOKEN")
            .env_remove("GENTLY_COLLECTOR_URL")
            .write_stdin(payload.to_string())
            .assert()
            .success();
    };

    run(serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": "sess-trail",
        "cwd": "/w",
        "transcript_path": main_tr.display().to_string()
    }));
    // Append a trailing main response AFTER Stop, before SubagentStop fires.
    let mut f = std::fs::OpenOptions::new().append(true).open(&main_tr).unwrap();
    use std::io::Write;
    writeln!(
        f,
        "{}",
        serde_json::json!({
            "type": "assistant",
            "sessionId": "sess-trail",
            "timestamp": "2026-04-01T12:00:03Z",
            "message": {
                "id": "msg_after_stop",
                "model": "claude-sonnet-4-6",
                "usage": {"input_tokens": 20, "output_tokens": 15}
            }
        })
    )
    .unwrap();
    run(serde_json::json!({
        "hook_event_name": "SubagentStop",
        "session_id": "sess-trail",
        "cwd": "/w",
        "agent_id": "sub1",
        "agent_type": "Explore",
        "transcript_path": main_tr.display().to_string(),
        "agent_transcript_path": sub_tr.display().to_string()
    }));

    let spans = usage_spans(&state);
    let ids: Vec<String> = spans
        .iter()
        .filter_map(|s| {
            s["attributes"].as_array()?.iter().find_map(|kv| {
                (kv["key"].as_str() == Some("gently.message.id"))
                    .then(|| kv["value"]["stringValue"].as_str().map(str::to_owned))
                    .flatten()
            })
        })
        .collect();
    assert!(ids.contains(&"msg_before_stop".to_string()));
    assert!(
        ids.contains(&"msg_after_stop".to_string()),
        "SubagentStop must catch up trailing main transcript lines: {ids:?}"
    );
}

#[test]
fn codex_stop_catches_up_compaction_usage_from_rollout_incrementally() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let rollout = dir.path().join("rollout-codex-1.jsonl");
    std::fs::write(
        &rollout,
        format!(
            "{}\n{}\n{}\n{}\n",
            serde_json::json!({
                "timestamp": "2026-04-01T12:00:00Z",
                "type": "session_meta",
                "payload": {"id": "cx-sess", "session_id": "cx-sess", "cwd": "/w", "source": "cli"}
            }),
            serde_json::json!({
                "timestamp": "2026-04-01T12:00:01Z",
                "type": "turn_context",
                "payload": {"turn_id": "t1", "model": "gpt-6.3-astra", "cwd": "/w"}
            }),
            serde_json::json!({
                "timestamp": "2026-04-01T12:00:02Z",
                "type": "token_usage_record",
                "payload": {
                    "response_id": "resp_compact_1",
                    "session_id": "cx-sess",
                    "thread_id": "cx-sess",
                    "turn_id": "t1",
                    "usage": {
                        "input_tokens": 5000,
                        "cached_input_tokens": 4000,
                        "output_tokens": 200,
                        "reasoning_output_tokens": 50,
                        "total_tokens": 5200
                    }
                }
            }),
            serde_json::json!({
                "timestamp": "2026-04-01T12:00:03Z",
                "type": "compacted",
                "payload": {"compaction_response_id": "resp_compact_1"}
            }),
        ),
    )
    .unwrap();

    Command::cargo_bin("gently")
        .unwrap()
        .args(["hook", "--harness", "codex"])
        .env("GENTLY_STATE_DIR", &state)
        .env("GENTLY_TENANT_ID", "personal")
        .env("GENTLY_DEVICE_ID", "capture-host")
        .env("GENTLY_CAPTURE_USAGE", "1")
        .env_remove("GENTLY_TOKEN")
        .env_remove("GENTLY_COLLECTOR_URL")
        .write_stdin(
            serde_json::json!({
                "hook_event_name": "Stop",
                "session_id": "cx-sess",
                "turn_id": "t1",
                "cwd": "/w",
                "transcript_path": rollout.display().to_string()
            })
            .to_string(),
        )
        .assert()
        .success();

    let spans = usage_spans(&state);
    assert_eq!(spans.len(), 1);
    let attr = |key: &str| -> Option<String> {
        spans[0]["attributes"].as_array()?.iter().find_map(|kv| {
            (kv["key"].as_str() == Some(key))
                .then(|| kv["value"]["stringValue"].as_str().map(str::to_owned))
                .flatten()
        })
    };
    assert_eq!(attr("gently.response_id").as_deref(), Some("resp_compact_1"));
    assert_eq!(attr("gently.request_kind").as_deref(), Some("compaction"));
    assert_eq!(attr("gently.model").as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(attr("gently.usage.copied").as_deref(), Some("true"));
    assert_eq!(attr("gently.usage.backfill").as_deref(), Some("original"));
}
