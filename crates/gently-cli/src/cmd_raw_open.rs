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
    assemble_chunked_refs, chunk_manifest, decrypt_bytes, load_identities,
    load_identities_from_reader, open, DeviceIdentity, RawObject, RawPayload, SignedManifest,
    TrustPin, VerifiedManifest,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::Path;
use zeroize::{Zeroize, Zeroizing};

const MAX_REQUEST_BYTES: u64 = 64 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 128 * 1024 * 1024;
const MAX_OBJECTS: usize = 20_000;
const CHUNK_DATA_FIELD: &str = "gently.chunk_data";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    /// Contents of the export's `telemetry/reader.age`.
    encrypted_identity: String,
    manifest: SignedManifest,
    trust: TrustPin,
    objects: Vec<RawObject>,
}

struct BoundedZeroizingWriter {
    buf: Zeroizing<Vec<u8>>,
    limit: usize,
}

impl BoundedZeroizingWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Zeroizing::new(Vec::with_capacity(limit.min(4096))),
            limit,
        }
    }
}

impl Write for BoundedZeroizingWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let new_len = self.buf.len().saturating_add(data.len());
        if new_len > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "open output exceeds 128 MiB limit",
            ));
        }
        if new_len > self.buf.capacity() {
            let next_cap = self
                .buf
                .capacity()
                .saturating_mul(2)
                .max(new_len)
                .min(self.limit);
            let mut replacement = Zeroizing::new(Vec::with_capacity(next_cap));
            replacement.extend_from_slice(&self.buf);
            self.buf = replacement;
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn run(identity: &Path, pinned_trust: Option<&Path>) -> anyhow::Result<()> {
    let _ = crate::disable_core_dumps();
    let mut raw = Zeroizing::new(Vec::new());
    std::io::stdin()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut raw)?;
    ensure!(
        raw.len() as u64 <= MAX_REQUEST_BYTES,
        "request exceeds limit"
    );
    let request: Request =
        serde_json::from_slice(&raw).map_err(|_| anyhow::anyhow!("invalid open request"))?;
    raw.zeroize();
    drop(raw);
    let output = open_export(identity, pinned_trust, request)?;
    let mut bounded = BoundedZeroizingWriter::new(MAX_OUTPUT_BYTES);
    serde_json::to_writer(&mut bounded, &output)
        .map_err(|_| anyhow::anyhow!("open output exceeds 128 MiB limit"))?;
    drop(output);
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&bounded.buf)?;
    stdout.write_all(b"\n")?;
    Ok(())
}

fn open_export(
    identity: &Path,
    pinned_trust: Option<&Path>,
    request: Request,
) -> anyhow::Result<OutputDocument> {
    ensure!(request.objects.len() <= MAX_OBJECTS, "too many raw objects");
    let verified = if let Some(trust_path) = pinned_trust {
        let mut bytes = Vec::new();
        crate::local_raw::open_regular_owned_file(trust_path)
            .context("pinned trust path is unsafe or unreadable")?
            .take(64 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 64 * 1024, "pinned trust exceeds 64 KiB");
        let pinned: TrustPin =
            serde_json::from_slice(&bytes).context("invalid pinned trust JSON")?;
        ensure!(
            request.trust.owner_verify_key_b64 == pinned.owner_verify_key_b64
                && request.trust.tenant_id == pinned.tenant_id,
            "export owner trust pin differs from local trust pin"
        );
        // Retained exports outlive their policy expiry; the signature and pinned trust bind them.
        VerifiedManifest::verify_at(&request.manifest, &pinned, 0)
            .context("export reader policy does not verify against local trust pin")?
    } else {
        VerifiedManifest::verify_at(&request.manifest, &request.trust, 0)
            .context("export reader policy does not verify")?
    };
    gently_store::private_fs::harden_existing_file(identity)
        .context("reader identity path is unsafe or unreadable")?;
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

#[derive(Serialize)]
struct OpenedEntry {
    raw_ref: String,
    device_id: String,
    session_id: String,
    event: String,
    fields: BTreeMap<String, String>,
}

impl Drop for OpenedEntry {
    fn drop(&mut self) {
        for v in self.fields.values_mut() {
            v.zeroize();
        }
    }
}

#[derive(Serialize)]
struct OutputDocument {
    version: u32,
    values: Vec<OpenedEntry>,
    failed: usize,
}

fn open_objects(
    objects: &[RawObject],
    reader: &gently_raw::ReaderIdentities,
    tenant: &str,
) -> anyhow::Result<OutputDocument> {
    let mut seen_refs = BTreeSet::new();
    for object in objects {
        ensure!(
            seen_refs.insert(object.context.raw_ref.as_str()),
            "duplicate raw_ref in open request"
        );
    }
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
    let is_chunk_data_payload = |payload: &RawPayload| -> bool {
        payload.fields.len() == 1 && payload.fields.contains_key(CHUNK_DATA_FIELD)
    };
    let mut manifests: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut corrupt_manifests: BTreeSet<String> = BTreeSet::new();
    for (raw_ref, payload) in &payloads {
        match chunk_manifest(payload) {
            Ok(Some(manifest)) => {
                let refs: Vec<String> = manifest.chunks.iter().map(|c| c.raw_ref.clone()).collect();
                manifests.insert(raw_ref.clone(), refs);
            }
            Ok(None) => {}
            Err(_) => {
                corrupt_manifests.insert(raw_ref.clone());
                failed += 1;
            }
        }
    }
    for raw_ref in &corrupt_manifests {
        payloads.remove(raw_ref);
    }
    let mut consumed_manifests: BTreeSet<String> = BTreeSet::new();
    let mut values: Vec<OpenedEntry> = Vec::new();
    for (raw_ref, refs) in &manifests {
        let assembled = payloads.get(raw_ref).and_then(|head| {
            let mut seen_parts = BTreeSet::new();
            let mut chunks: Vec<&RawPayload> = Vec::with_capacity(refs.len());
            for part in refs {
                if !seen_parts.insert(part.as_str()) || part == raw_ref {
                    return None;
                }
                let chunk = payloads.get(part)?;
                if !(is_chunk_data_payload(chunk)
                    && chunk.context.tenant_id == head.context.tenant_id
                    && chunk.context.device_id == head.context.device_id
                    && chunk.context.key_epoch == head.context.key_epoch
                    && chunk.context.session_id == head.context.session_id
                    && chunk.context.harness == head.context.harness
                    && chunk.context.event == head.context.event
                    && chunk.context.raw_ref == *part)
                {
                    return None;
                }
                chunks.push(chunk);
            }
            Some(assemble_chunked_refs(head, &chunks))
        });
        consumed_manifests.insert(raw_ref.clone());
        match assembled {
            Some(Ok(payload)) => {
                payloads.remove(raw_ref);
                for part in refs {
                    payloads.remove(part);
                }
                values.push(entry(raw_ref, &payload));
            }
            Some(Err(_)) | None => {
                failed += 1;
            }
        }
    }
    for (raw_ref, payload) in payloads {
        if consumed_manifests.contains(&raw_ref) {
            continue;
        }
        if payload.fields.contains_key(CHUNK_DATA_FIELD) {
            // Unreferenced/orphan raw chunk must not surface as a normal opened entry.
            failed += 1;
        } else {
            values.push(entry(&raw_ref, &payload));
        }
    }
    values.sort_by(|a, b| a.raw_ref.cmp(&b.raw_ref));
    Ok(OutputDocument {
        version: 1,
        values,
        failed,
    })
}

fn entry(raw_ref: &str, payload: &RawPayload) -> OpenedEntry {
    OpenedEntry {
        raw_ref: raw_ref.to_owned(),
        device_id: payload.context.device_id.clone(),
        session_id: payload.context.session_id.clone(),
        event: payload.context.event.clone(),
        fields: payload.fields.clone(),
    }
}
