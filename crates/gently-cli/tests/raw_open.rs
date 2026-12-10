//! `gently raw open` unseals a retained export's run reader with an explicit
//! identity and opens its raw objects, refusing foreign objects and readers.
use age::secrecy::ExposeSecret;
use assert_cmd::Command;
use gently_raw::enrollment::issue_workspace;
use gently_raw::{
    new_raw_ref, seal, seal_chunked, DeviceIdentity, OwnerKey, RawContext, VerifiedManifest,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

fn context(tenant: &str, event: &str) -> RawContext {
    RawContext {
        tenant_id: tenant.into(),
        device_id: "captain".into(),
        key_epoch: 1,
        raw_ref: new_raw_ref(),
        session_id: "session-root".into(),
        harness: "codex".into(),
        event: event.into(),
    }
}

fn identity_file(
    dir: &std::path::Path,
    name: &str,
    identity: &DeviceIdentity,
) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("{}\n", identity.to_string().expose_secret())).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

#[test]
fn opens_plain_and_chunked_values_and_counts_foreign_objects() {
    let dir = tempfile::tempdir().unwrap();
    let owner_reader = gently_raw::generate_device_identity();
    let owner = OwnerKey::generate();
    let enrollment = issue_workspace(
        &owner,
        &[owner_reader.to_public().to_string()],
        "tenant-a",
        4_000_000_000,
    )
    .unwrap();
    let verified = VerifiedManifest::verify_at(&enrollment.manifest, &enrollment.trust, 0).unwrap();
    let prompt = seal(
        &verified,
        context("tenant-a", "UserPromptSubmit"),
        BTreeMap::from([("gently.prompt".to_owned(), "hello root".to_owned())]),
        BTreeMap::new(),
    )
    .unwrap();
    let big_text = "x".repeat(600_000);
    let big_context = context("tenant-a", "PostToolUse");
    let big_ref = big_context.raw_ref.clone();
    let chunked = seal_chunked(
        &verified,
        big_context,
        BTreeMap::from([("gently.tool_response".to_owned(), big_text.clone())]),
        BTreeMap::from([(
            "gently.tool_response".to_owned(),
            vec!["0123456789abcdef".to_owned()],
        )]),
    )
    .unwrap();
    assert!(chunked.len() > 1, "the large value must be chunked");
    let other = issue_workspace(
        &owner,
        &[owner_reader.to_public().to_string()],
        "tenant-b",
        4_000_000_000,
    )
    .unwrap();
    let other_verified = VerifiedManifest::verify_at(&other.manifest, &other.trust, 0).unwrap();
    let foreign = seal(
        &other_verified,
        context("tenant-b", "Stop"),
        BTreeMap::from([("gently.prompt".to_owned(), "not this workspace".to_owned())]),
        BTreeMap::new(),
    )
    .unwrap();
    let mut objects = vec![serde_json::to_value(&prompt).unwrap()];
    objects.extend(chunked.iter().map(|o| serde_json::to_value(o).unwrap()));
    objects.push(serde_json::to_value(&foreign).unwrap());
    let request = json!({
        "encrypted_identity": enrollment.encrypted_identity,
        "manifest": enrollment.manifest,
        "trust": enrollment.trust,
        "objects": objects,
    });
    let identity = identity_file(dir.path(), "reader.txt", &owner_reader);
    let output = Command::cargo_bin("gently")
        .unwrap()
        .args(["raw", "open", "--identity"])
        .arg(&identity)
        .write_stdin(serde_json::to_vec(&request).unwrap())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    let values = value["values"].as_array().unwrap();
    assert_eq!(values.len(), 2, "chunk parts are folded into their event");
    let by_ref = |raw_ref: &str| {
        values
            .iter()
            .find(|v| v["raw_ref"] == raw_ref)
            .unwrap()
            .clone()
    };
    assert_eq!(
        by_ref(&prompt.context.raw_ref)["fields"]["gently.prompt"],
        "hello root"
    );
    assert_eq!(by_ref(&prompt.context.raw_ref)["event"], "UserPromptSubmit");
    assert_eq!(
        by_ref(&big_ref)["fields"]["gently.tool_response"]
            .as_str()
            .unwrap()
            .len(),
        big_text.len()
    );
    assert_eq!(
        value["failed"], 1,
        "the foreign tenant's object is not opened"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("AGE-SECRET-KEY"));
}

#[test]
fn refuses_an_identity_that_cannot_open_the_reader() {
    let dir = tempfile::tempdir().unwrap();
    let owner_reader = gently_raw::generate_device_identity();
    let owner = OwnerKey::generate();
    let enrollment = issue_workspace(
        &owner,
        &[owner_reader.to_public().to_string()],
        "tenant-a",
        4_000_000_000,
    )
    .unwrap();
    let request = json!({
        "encrypted_identity": enrollment.encrypted_identity,
        "manifest": enrollment.manifest,
        "trust": enrollment.trust,
        "objects": [],
    });
    let stranger = identity_file(
        dir.path(),
        "stranger.txt",
        &gently_raw::generate_device_identity(),
    );
    let output = Command::cargo_bin("gently")
        .unwrap()
        .args(["raw", "open", "--identity"])
        .arg(&stranger)
        .write_stdin(serde_json::to_vec(&request).unwrap())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot open the export's reader"));
    assert!(output.stdout.is_empty());
}

#[test]
fn rejects_duplicate_raw_refs_counts_orphan_chunks_as_failed_and_redacts_json_errors() {
    let dir = tempfile::tempdir().unwrap();
    let owner_reader = gently_raw::generate_device_identity();
    let owner = OwnerKey::generate();
    let enrollment = issue_workspace(
        &owner,
        &[owner_reader.to_public().to_string()],
        "tenant-a",
        4_000_000_000,
    )
    .unwrap();
    let verified = VerifiedManifest::verify_at(&enrollment.manifest, &enrollment.trust, 0).unwrap();
    let identity = identity_file(dir.path(), "reader.txt", &owner_reader);

    // 1. Malformed JSON error must not echo input content.
    let bad_out = Command::cargo_bin("gently")
        .unwrap()
        .args(["raw", "open", "--identity"])
        .arg(&identity)
        .write_stdin(b"SENSITIVE_PLAINTEXT_MARKER {not json")
        .output()
        .unwrap();
    assert!(!bad_out.status.success());
    assert!(!String::from_utf8_lossy(&bad_out.stderr).contains("SENSITIVE_PLAINTEXT_MARKER"));

    // 2. Duplicate raw_ref rejected.
    let obj = seal(
        &verified,
        context("tenant-a", "UserPromptSubmit"),
        BTreeMap::from([("gently.prompt".to_owned(), "hello".to_owned())]),
        BTreeMap::new(),
    )
    .unwrap();
    let dup_req = json!({
        "encrypted_identity": enrollment.encrypted_identity,
        "manifest": enrollment.manifest,
        "trust": enrollment.trust,
        "objects": [obj.clone(), obj.clone()],
    });
    let dup_out = Command::cargo_bin("gently")
        .unwrap()
        .args(["raw", "open", "--identity"])
        .arg(&identity)
        .write_stdin(serde_json::to_vec(&dup_req).unwrap())
        .output()
        .unwrap();
    assert!(!dup_out.status.success());
    assert!(String::from_utf8_lossy(&dup_out.stderr).contains("duplicate raw_ref"));

    // 3. Orphan chunk (only chunk_data, missing manifest) increments failed and does not emit chunk_data.
    let orphan_chunk = seal(
        &verified,
        context("tenant-a", "PostToolUse"),
        BTreeMap::from([("gently.chunk_data".to_owned(), "YQ==".to_owned())]),
        BTreeMap::new(),
    )
    .unwrap();
    let orphan_req = json!({
        "encrypted_identity": enrollment.encrypted_identity,
        "manifest": enrollment.manifest,
        "trust": enrollment.trust,
        "objects": [orphan_chunk],
    });
    let orphan_out = Command::cargo_bin("gently")
        .unwrap()
        .args(["raw", "open", "--identity"])
        .arg(&identity)
        .write_stdin(serde_json::to_vec(&orphan_req).unwrap())
        .output()
        .unwrap();
    assert!(orphan_out.status.success());
    let orphan_json: Value = serde_json::from_slice(&orphan_out.stdout).unwrap();
    assert_eq!(orphan_json["values"].as_array().unwrap().len(), 0);
    assert_eq!(orphan_json["failed"], 1);

    // 4. Forged chunk manifest referencing a legitimate event must not suppress that event.
    let legit_event = seal(
        &verified,
        context("tenant-a", "UserPromptSubmit"),
        BTreeMap::from([(
            "gently.prompt".to_owned(),
            "legit prompt survives".to_owned(),
        )]),
        BTreeMap::new(),
    )
    .unwrap();
    let manifest_body = serde_json::json!({
        "version": 1,
        "total_bytes": 100,
        "chunks": [{"raw_ref": legit_event.context.raw_ref, "bytes": 100, "sha256": "0".repeat(64)}],
        "fields": ["gently.prompt"]
    });
    let forged_manifest = seal(
        &verified,
        context("tenant-a", "UserPromptSubmit"),
        BTreeMap::from([(
            "gently.chunk_manifest".to_owned(),
            manifest_body.to_string(),
        )]),
        BTreeMap::new(),
    )
    .unwrap();
    let forged_req = json!({
        "encrypted_identity": enrollment.encrypted_identity,
        "manifest": enrollment.manifest,
        "trust": enrollment.trust,
        "objects": [forged_manifest, legit_event.clone()],
    });
    let forged_out = Command::cargo_bin("gently")
        .unwrap()
        .args(["raw", "open", "--identity"])
        .arg(&identity)
        .write_stdin(serde_json::to_vec(&forged_req).unwrap())
        .output()
        .unwrap();
    assert!(forged_out.status.success());
    let forged_json: Value = serde_json::from_slice(&forged_out.stdout).unwrap();
    assert_eq!(forged_json["failed"], 1);
    let vals = forged_json["values"].as_array().unwrap();
    assert_eq!(vals.len(), 1);
    assert_eq!(vals[0]["raw_ref"], legit_event.context.raw_ref);
    assert_eq!(vals[0]["fields"]["gently.prompt"], "legit prompt survives");
}
