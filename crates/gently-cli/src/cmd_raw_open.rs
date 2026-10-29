//! Open the raw values of a retained workspace export for an explicit reader.
//!
//! A workspace export keeps its run-scoped reader identity sealed to the
//! owner's reader recipients (`reader.age`), its signed reader policy, and
//! every raw object. `gently raw open --identity PATH` reads one JSON request
//! on stdin, unseals the run reader with the given identity (a Secure Enclave
//! identity asks for user presence once), checks that reader against the
//! verified policy, opens each object against its own authenticated context,
//! reassembles chunked events, and writes the plaintext fields as one JSON
//! document on stdout. Nothing is written to disk.

use anyhow::{ensure, Context};
use gently_raw::{
    assemble_chunked, chunk_manifest, decrypt_bytes, load_identities, load_identities_from_reader,
    open, DeviceIdentity, RawObject, RawPayload, SignedManifest, TrustPin, VerifiedManifest,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::Path;
use zeroize::Zeroizing;

const MAX_REQUEST_BYTES: u64 = 64 * 1024 * 1024;
const MAX_OBJECTS: usize = 20_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    /// Contents of the export's `telemetry/reader.age`.
    encrypted_identity: String,
    manifest: SignedManifest,
    trust: TrustPin,
    objects: Vec<RawObject>,
}

pub fn run(identity: &Path) -> anyhow::Result<()> {
    let mut raw = Vec::new();
    std::io::stdin()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut raw)?;
    ensure!(
        raw.len() as u64 <= MAX_REQUEST_BYTES,
        "request exceeds limit"
    );
    let request: Request = serde_json::from_slice(&raw).context("invalid open request")?;
    let output = open_export(identity, request)?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&serde_json::to_vec(&output)?)?;
    stdout.write_all(b"\n")?;
    Ok(())
}

fn open_export(identity: &Path, request: Request) -> anyhow::Result<Value> {
    ensure!(request.objects.len() <= MAX_OBJECTS, "too many raw objects");
    // Retained exports outlive their policy expiry; the signature still binds them.
    let verified = VerifiedManifest::verify_at(&request.manifest, &request.trust, 0)
        .context("export reader policy does not verify")?;
    let owner_readers = load_identities(identity).context("cannot load reader identity")?;
    let run_reader = unseal_run_reader(&request.encrypted_identity, &owner_readers, &verified)?;
    open_objects(
        &request.objects,
        &run_reader,
        &verified.manifest().tenant_id,
    )
}

fn unseal_run_reader(
    encrypted: &str,
    owner_readers: &gently_raw::ReaderIdentities,
    verified: &VerifiedManifest,
) -> anyhow::Result<gently_raw::ReaderIdentities> {
    let plaintext = decrypt_bytes(encrypted.trim(), owner_readers, 64 * 1024)
        .context("this identity cannot open the export's reader")?;
    let text = Zeroizing::new(
        std::str::from_utf8(&plaintext)
            .context("invalid run reader identity")?
            .trim()
            .to_owned(),
    );
    let reader: DeviceIdentity = text
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid run reader identity"))?;
    let recipient = reader.to_public().to_string();
    ensure!(
        verified
            .manifest()
            .readers
            .iter()
            .any(|entry| entry.recipient == recipient),
        "run reader is not in the export's verified policy"
    );
    load_identities_from_reader(text.as_bytes()).context("invalid run reader identity")
}

fn open_objects(
    objects: &[RawObject],
    reader: &gently_raw::ReaderIdentities,
    tenant: &str,
) -> anyhow::Result<Value> {
    let mut payloads: HashMap<String, RawPayload> = HashMap::new();
    let mut failed = 0usize;
    for object in objects {
        if object.context.tenant_id != tenant {
            failed += 1;
            continue;
        }
        match open(object, &object.context, reader) {
            Ok(payload) => {
                payloads.insert(object.context.raw_ref.clone(), payload);
            }
            Err(_) => failed += 1,
        }
    }
    // Chunk parts are listed by their manifest; they are not events of their own.
    let mut parts: BTreeSet<String> = BTreeSet::new();
    let mut manifests: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (raw_ref, payload) in &payloads {
        if let Ok(Some(manifest)) = chunk_manifest(payload) {
            let refs: Vec<String> = manifest.chunks.iter().map(|c| c.raw_ref.clone()).collect();
            parts.extend(refs.iter().cloned());
            manifests.insert(raw_ref.clone(), refs);
        }
    }
    let mut values = Vec::new();
    for (raw_ref, refs) in &manifests {
        let mut chunks = Vec::with_capacity(refs.len());
        let mut complete = true;
        for part in refs {
            match payloads.remove(part) {
                Some(payload) => chunks.push(payload),
                None => {
                    complete = false;
                    break;
                }
            }
        }
        let Some(head) = payloads.remove(raw_ref) else {
            continue;
        };
        match complete.then(|| assemble_chunked(&head, &chunks)) {
            Some(Ok(payload)) => values.push(entry(raw_ref, &payload)),
            _ => failed += 1,
        }
    }
    for (raw_ref, payload) in &payloads {
        if !parts.contains(raw_ref) && !manifests.contains_key(raw_ref) {
            values.push(entry(raw_ref, payload));
        }
    }
    values.sort_by(|a, b| a["raw_ref"].as_str().cmp(&b["raw_ref"].as_str()));
    Ok(json!({"version": 1, "values": values, "failed": failed}))
}

fn entry(raw_ref: &str, payload: &RawPayload) -> Value {
    json!({
        "raw_ref": raw_ref,
        "device_id": payload.context.device_id,
        "session_id": payload.context.session_id,
        "event": payload.context.event,
        "fields": payload.fields,
    })
}
