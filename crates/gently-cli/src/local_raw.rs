//! Encrypt raw fields before persistence; decrypt only at the explicit reader.

use crate::{config::Config, query_client::SpanRow};
use anyhow::{ensure, Context, Result};
use gently_core::Span;
use gently_harness::{Attrs, Parsed, SpanOp};
#[cfg(test)]
use gently_raw::ReaderIdentities;
use gently_raw::{RawContext, RawObject, RawPayload, SignedManifest, TrustPin, VerifiedManifest};
use gently_store::Store;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
};
use zeroize::{Zeroize, Zeroizing};

const RAW_FIELDS: &[&str] = &[
    "gently.prompt",
    "gently.assistant",
    "gently.tool_input",
    "gently.tool_response",
    "gently.reason",
    "gently.compact_instructions",
    "gently.compact_summary",
    "gently.tool_calls",
    "gently.error",
    "gently.error_details",
    "gently.hook_payload",
    "gently.message.delta",
    "gently.instruction_file",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyState {
    Disabled,
    Unavailable,
    Expired(u64),
    ExpiringSoon(u64),
    Valid(u64),
}
impl PolicyState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Unavailable => "unavailable",
            Self::Expired(_) => "expired",
            Self::ExpiringSoon(_) => "expiring_soon",
            Self::Valid(_) => "valid",
        }
    }
    pub fn expires(self) -> Option<u64> {
        match self {
            Self::Expired(expires) | Self::ExpiringSoon(expires) | Self::Valid(expires) => {
                Some(expires)
            }
            Self::Disabled | Self::Unavailable => None,
        }
    }
    fn at(expires: u64, now: u64) -> Self {
        if expires <= now {
            Self::Expired(expires)
        } else if expires - now <= 7 * 24 * 3600 {
            Self::ExpiringSoon(expires)
        } else {
            Self::Valid(expires)
        }
    }
}

pub fn policy_health(cfg: &Config) -> PolicyState {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|v| v.as_secs())
        .unwrap_or(u64::MAX);
    policy_state(cfg, now)
}

/// Inspect only authenticated public policy. This never opens a reader identity.
pub fn policy_state(cfg: &Config, now: u64) -> PolicyState {
    if !cfg.capture_raw_values {
        return PolicyState::Disabled;
    }
    let inspect = || -> Result<u64> {
        let signed: SignedManifest =
            read_public_json(cfg.raw_manifest.as_deref().context("missing policy")?)?;
        let pin: TrustPin = read_public_json(cfg.raw_trust.as_deref().context("missing trust")?)?;
        let verified = VerifiedManifest::verify_at(&signed, &pin, 0)?;
        ensure!(
            verified.manifest().tenant_id == cfg.tenant_id,
            "wrong tenant"
        );
        Ok(verified.manifest().expires_unix_secs)
    };
    match inspect() {
        Err(_) => PolicyState::Unavailable,
        Ok(expires) => PolicyState::at(expires, now),
    }
}

/// In-memory raw material plus authenticated public recipient policy. Capture
/// never opens an identity file or invokes a private-key provider.
pub struct PreparedRaw {
    manifest: VerifiedManifest,
    context: RawContext,
    fields: BTreeMap<String, String>,
}

impl Drop for PreparedRaw {
    fn drop(&mut self) {
        for v in self.fields.values_mut() {
            v.zeroize();
        }
    }
}

/// Clear content fingerprints and references created by a failed raw attempt
/// before committing its metadata-only replacement.
pub fn metadata_only(parsed: &mut Parsed) {
    for op in &mut parsed.ops {
        op_attrs_mut(op).retain(|(key, _)| !key.ends_with(".sha256") && !key.ends_with(".raw_ref"));
    }
}

/// PostToolBatch repeats every call's input and response, already sealed once
/// by that call's PostToolUse/PostToolUseFailure. Record lengths only; sealing
/// again re-encrypted ~28% of all raw bytes.
fn duplicates_sealed_content(parsed: &Parsed) -> bool {
    parsed.event_name == "PostToolBatch"
}

/// Remove unkeyed content hashes unconditionally, then attach opaque refs only
/// when trusted recipient policy permits encryption. Failed capture preserves
/// length-only telemetry; it never falls back to plaintext or content hashes.
pub fn prepare(
    cfg: &Config,
    raw: &Value,
    parsed: &mut Parsed,
    harness: &str,
    mut extra_fields: BTreeMap<String, zeroize::Zeroizing<String>>,
) -> Result<Option<PreparedRaw>> {
    metadata_only(parsed);
    if !cfg.capture_raw_values || duplicates_sealed_content(parsed) {
        return Ok(None);
    }
    let mut fields = BTreeMap::from([("gently.hook_payload".into(), serde_json::to_string(raw)?)]);
    for op in &parsed.ops {
        for (key, _) in op_attrs(op) {
            if let Some(base) = key.strip_suffix(".bytes") {
                if let Some(extra) = extra_fields.remove(base) {
                    if !extra.trim().is_empty() {
                        fields.insert(base.to_string(), extra.to_string());
                    }
                } else if let Some(value) = extract_field(raw, base)? {
                    fields.insert(base.to_string(), value);
                }
            }
        }
    }
    if fields.is_empty() {
        return Ok(None);
    }
    let signed: SignedManifest = read_public_json(
        cfg.raw_manifest
            .as_deref()
            .context("raw capture requires a recipient manifest")?,
    )?;
    let pin: TrustPin = read_public_json(
        cfg.raw_trust
            .as_deref()
            .context("raw capture requires a local trust pin")?,
    )?;
    let manifest = VerifiedManifest::verify(&signed, &pin)?;
    ensure!(
        manifest.manifest().tenant_id == cfg.tenant_id,
        "recipient manifest belongs to another tenant"
    );
    let context = RawContext {
        tenant_id: cfg.tenant_id.clone(),
        device_id: cfg.device_id.clone(),
        key_epoch: manifest.manifest().key_epoch,
        raw_ref: gently_raw::new_raw_ref(),
        session_id: parsed.session_id.clone(),
        harness: harness.into(),
        event: {
            ensure!(!parsed.event_name.is_empty(), "raw event is missing");
            parsed.event_name.clone()
        },
    };
    for op in &mut parsed.ops {
        let attrs = op_attrs_mut(op);
        for base in fields.keys() {
            if attrs.iter().any(|(key, _)| key == &format!("{base}.bytes")) {
                attrs.push((format!("{base}.raw_ref"), context.raw_ref.clone()));
            }
        }
    }
    Ok(Some(PreparedRaw {
        manifest,
        context,
        fields,
    }))
}

impl PreparedRaw {
    pub fn reference(&self) -> &str {
        &self.context.raw_ref
    }
    /// Run inside the event transaction, after apply, so field bindings cover
    /// both emitted spans and pending tools whose close arrives in a later hook.
    pub fn seal_for_spans(mut self, store: &Store, spans: &[Span]) -> Result<Vec<RawObject>> {
        let mut bindings: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for span in spans {
            collect_bindings(
                &mut bindings,
                &span.span_id.to_hex(),
                &span.attributes,
                &self.context.raw_ref,
            );
        }
        for (span_id, attrs_json) in
            store.open_span_attributes_with_reference(&self.context.raw_ref)?
        {
            let attrs: Attrs =
                serde_json::from_str(&attrs_json).context("invalid pending span attributes")?;
            collect_bindings(&mut bindings, &span_id, &attrs, &self.context.raw_ref);
        }
        for ids in bindings.values_mut() {
            ids.sort();
            ids.dedup();
        }
        ensure!(
            self.fields.keys().all(|field| bindings.contains_key(field)),
            "raw field has no owning span"
        );
        let fields = std::mem::take(&mut self.fields);
        Ok(gently_raw::seal_chunked(
            &self.manifest,
            self.context.clone(),
            fields,
            bindings,
        )?)
    }
}

fn collect_bindings(
    bindings: &mut BTreeMap<String, Vec<String>>,
    span_id: &str,
    attrs: &Attrs,
    reference: &str,
) {
    for (key, value) in attrs {
        if value == reference {
            if let Some(base) = key
                .strip_suffix(".raw_ref")
                .filter(|base| RAW_FIELDS.contains(base))
            {
                bindings
                    .entry(base.into())
                    .or_default()
                    .push(span_id.into());
            }
        }
    }
}

/// Verify the configured public recipient manifest and trust pin without touching
/// any private key material. Returns `Ok(None)` when raw capture policy is absent.
pub fn load_verified_manifest(cfg: &Config) -> Result<Option<VerifiedManifest>> {
    let (Some(manifest_path), Some(trust_path)) =
        (cfg.raw_manifest.as_deref(), cfg.raw_trust.as_deref())
    else {
        return Ok(None);
    };
    let signed: SignedManifest = read_public_json(manifest_path)?;
    let pin: TrustPin = read_public_json(trust_path)?;
    let verified = VerifiedManifest::verify(&signed, &pin)?;
    ensure!(
        verified.manifest().tenant_id == cfg.tenant_id,
        "recipient manifest belongs to another tenant"
    );
    Ok(Some(verified))
}

pub(crate) fn open_regular_owned_file(path: &Path) -> Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::io::FromRawFd;

        let path_cstr = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| anyhow::anyhow!("file path contains NUL"))?;
        let fd = unsafe {
            libc::open(
                path_cstr.as_ptr(),
                libc::O_RDONLY
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_NOCTTY
                    | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        ensure!(meta.file_type().is_file(), "expected a regular file");
        ensure!(
            meta.uid() == unsafe { libc::geteuid() },
            "file must be owned by the current user"
        );
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if (flags & libc::O_NONBLOCK) != 0
            && unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) }
                < 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        Ok(std::fs::File::open(path)?)
    }
}

fn read_public_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let mut bytes = Vec::new();
    open_regular_owned_file(path)?
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 64 * 1024,
        "public recipient policy is too large"
    );
    serde_json::from_slice(&bytes).context("invalid public recipient policy")
}

fn extract_field(raw: &Value, base: &str) -> Result<Option<String>> {
    let strings: &[&str] = match base {
        "gently.prompt" => &["prompt", "user_prompt", "user", "lastUserInput"],
        "gently.assistant" => &[
            "last_assistant_message",
            "assistant",
            "assistant_message",
            "lastAssistantMessage",
            "assistantMessage",
        ],
        "gently.reason" => &["reason"],
        "gently.message.delta" => &["delta"],
        "gently.instruction_file" => &["file_path"],
        "gently.compact_instructions" => &["custom_instructions"],
        "gently.compact_summary" => &["compact_summary"],
        "gently.error" => &["error"],
        _ => &[],
    };
    let require_nonempty = matches!(base, "gently.prompt" | "gently.assistant");
    for field in strings {
        if let Some(value) = raw.get(*field).and_then(Value::as_str) {
            if require_nonempty && value.trim().is_empty() {
                continue;
            }
            return Ok(Some(value.into()));
        }
    }
    match base {
        "gently.tool_input" => raw
            .get("tool_input")
            .or_else(|| raw.get("toolCall").and_then(|tc| tc.get("args")))
            .map(serde_json::to_string)
            .transpose()
            .map_err(Into::into),
        "gently.tool_response" => {
            if let Some(value) = raw.get("tool_response") {
                return Ok(Some(serde_json::to_string(value)?));
            }
            match raw.get("result") {
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(v) if !v.is_null() => Ok(Some(serde_json::to_string(v)?)),
                _ => Ok(None),
            }
        }
        "gently.tool_calls" => raw
            .get("tool_calls")
            .map(serde_json::to_string)
            .transpose()
            .map_err(Into::into),
        "gently.error_details" => raw
            .get("error_details")
            .map(serde_json::to_string)
            .transpose()
            .map_err(Into::into),
        _ => Ok(None),
    }
}

fn op_attrs(op: &SpanOp) -> &Attrs {
    op.observation_attrs()
}
fn op_attrs_mut(op: &mut SpanOp) -> &mut Attrs {
    op.observation_attrs_mut()
}

/// Unique raw refs needed to hydrate a collector row. Field names and reference
/// framing are checked before either a local lookup or cloud request.
pub fn row_references(row: &SpanRow) -> Result<Vec<String>> {
    row_references_for_fields(row, None)
}

/// Unique raw refs needed for either all fields (`None`) or a restricted field
/// allowlist (`Some`), while still validating every `.raw_ref` attribute on the row.
pub fn row_references_for_fields(
    row: &SpanRow,
    allowed_fields: Option<&[&str]>,
) -> Result<Vec<String>> {
    let Some(blob) = row.attrs_json.as_deref() else {
        return Ok(Vec::new());
    };
    let attrs = crate::json_fidelity::parse(blob).context("invalid span attributes")?;
    let mut seen_fields = BTreeSet::new();
    let mut refs = BTreeSet::new();
    for attr in attrs.as_array().context("invalid span attribute shape")? {
        let Some(base) = attr
            .get("key")
            .and_then(Value::as_str)
            .and_then(|key| key.strip_suffix(".raw_ref"))
        else {
            continue;
        };
        ensure!(RAW_FIELDS.contains(&base), "unknown raw field reference");
        ensure!(
            seen_fields.insert(base),
            "duplicate raw field reference attribute"
        );
        let reference = attr
            .get("value")
            .and_then(|v| v.get("stringValue"))
            .and_then(Value::as_str)
            .context("invalid raw reference")?;
        ensure!(
            reference.len() == 32
                && reference
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid raw reference"
        );
        if allowed_fields.is_none_or(|allowed| allowed.contains(&base)) {
            refs.insert(reference.to_string());
        }
    }
    Ok(refs.into_iter().collect())
}

/// Authenticate the object context and its field-to-span binding before adding
/// plaintext to this in-memory result. The collector never receives this row.
#[cfg(test)]
fn resolve_row(
    tenant_id: &str,
    row: &mut SpanRow,
    object: &RawObject,
    identities: &ReaderIdentities,
) -> Result<()> {
    validate_row_context(tenant_id, row, &object.context)?;
    let payload = gently_raw::open(object, &object.context, identities)?;
    resolve_payload_for_fields(tenant_id, row, &payload, None)
}

/// Check each row independently before either unlocking or using a cached
/// authenticated payload. Its enclosing object is never trusted as row context.
pub(crate) fn validate_row_context(
    tenant_id: &str,
    row: &SpanRow,
    context: &RawContext,
) -> Result<()> {
    ensure!(
        row_references(row)?.contains(&context.raw_ref),
        "raw reference does not belong to this row"
    );
    ensure!(
        row.resource_attr("gently.tenant_id").as_deref() == Some(tenant_id),
        "raw row tenant mismatch"
    );
    let mut expected = context.clone();
    expected.tenant_id = tenant_id.into();
    expected.session_id = row
        .session_id
        .clone()
        .context("raw row session is missing")?;
    expected.harness = row.harness.clone().context("raw row harness is missing")?;
    expected.device_id = row
        .resource_attr("gently.device_id")
        .context("raw row device is missing")?;
    ensure!(
        &expected == context,
        "raw object context does not match this row"
    );
    Ok(())
}

pub(crate) fn zeroize_json_value(v: &mut Value) {
    match v {
        Value::String(s) => s.zeroize(),
        Value::Array(arr) => {
            for item in arr {
                zeroize_json_value(item);
            }
        }
        Value::Object(map) => {
            for (mut key, mut val) in std::mem::take(map) {
                key.zeroize();
                zeroize_json_value(&mut val);
            }
        }
        Value::Number(n) => {
            // Note: with `serde_json` `arbitrary_precision`, Number stores a heap String
            // that cannot be overwritten in-place; secrets are stored only in Value::String.
            *n = serde_json::Number::from(0);
        }
        Value::Null | Value::Bool(_) => {}
    }
}

struct JsonValueZeroizeGuard(Value);

impl Drop for JsonValueZeroizeGuard {
    fn drop(&mut self) {
        zeroize_json_value(&mut self.0);
    }
}

struct JsonVecZeroizeGuard(Vec<Value>);

impl Drop for JsonVecZeroizeGuard {
    fn drop(&mut self) {
        for item in &mut self.0 {
            zeroize_json_value(item);
        }
    }
}

/// Hydrate from an already authenticated, request-local payload. Context and
/// field-to-span ownership still apply to every row that references it.
pub(crate) fn resolve_payload_for_fields(
    tenant_id: &str,
    row: &mut SpanRow,
    payload: &RawPayload,
    allowed_fields: Option<&[&str]>,
) -> Result<()> {
    validate_row_context(tenant_id, row, &payload.context)?;
    let blob = row
        .attrs_json
        .as_ref()
        .context("raw row attributes are missing")?;
    let mut attrs_guard = JsonValueZeroizeGuard(
        crate::json_fidelity::parse(blob).context("invalid span attributes")?,
    );
    let mut additions_guard = JsonVecZeroizeGuard(Vec::new());
    {
        let arr = attrs_guard
            .0
            .as_array_mut()
            .context("invalid span attribute shape")?;
        for attr in arr.iter() {
            if attr
                .get("value")
                .and_then(|v| v.get("stringValue"))
                .and_then(Value::as_str)
                != Some(payload.context.raw_ref.as_str())
            {
                continue;
            }
            let Some(base) = attr
                .get("key")
                .and_then(Value::as_str)
                .and_then(|key| key.strip_suffix(".raw_ref"))
            else {
                continue;
            };
            if allowed_fields.is_some_and(|allowed| !allowed.contains(&base)) {
                continue;
            }
            ensure!(
                payload
                    .bindings
                    .get(base)
                    .is_some_and(|ids| ids.contains(&row.span_id)),
                "raw field belongs to another span"
            );
            let raw = payload
                .fields
                .get(base)
                .context("encrypted raw field is missing")?;
            additions_guard
                .0
                .push(json!({"key":base,"value":{"stringValue":raw}}));
        }
        for addition in additions_guard.0.drain(..) {
            let add_key = addition.get("key");
            let mut idx = 0usize;
            while idx < arr.len() {
                if arr[idx].get("key") == add_key {
                    let mut removed = arr.remove(idx);
                    zeroize_json_value(&mut removed);
                } else {
                    idx += 1;
                }
            }
            arr.push(addition);
        }
    }
    let next_attrs = to_zeroizing_json_string(&attrs_guard.0)?;
    if let Some(prev) = row.attrs_json.as_mut() {
        prev.zeroize();
    }
    row.attrs_json = Some(next_attrs);
    Ok(())
}

struct ZeroizingJsonWriter(Zeroizing<Vec<u8>>);

impl std::io::Write for ZeroizingJsonWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let new_len = self.0.len().saturating_add(data.len());
        if new_len > self.0.capacity() {
            let next_cap = self.0.capacity().saturating_mul(2).max(new_len).max(4096);
            let mut grown = Zeroizing::new(Vec::with_capacity(next_cap));
            grown.extend_from_slice(&self.0);
            self.0 = grown;
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn to_zeroizing_json_string(value: &Value) -> Result<String> {
    let mut writer = ZeroizingJsonWriter(Zeroizing::new(Vec::with_capacity(4096)));
    serde_json::to_writer(&mut writer, value)?;
    let bytes = std::mem::take(&mut *writer.0);
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("serialized JSON was invalid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gently_raw::{Manifest, OwnerKey, Recipient};

    fn fixture() -> (RawObject, ReaderIdentities, SpanRow) {
        let identity = gently_raw::generate_device_identity();
        let owner = OwnerKey::generate();
        let manifest = Manifest {
            version: 1,
            tenant_id: "personal".into(),
            key_epoch: 1,
            expires_unix_secs: 4_102_444_800,
            readers: vec![Recipient {
                device_id: "reader".into(),
                key_id: "key".into(),
                recipient: identity.to_public().to_string(),
            }],
        };
        let pin = TrustPin {
            tenant_id: "personal".into(),
            owner_verify_key_b64: owner.verification_key_b64(),
            min_epoch: 1,
            manifest_digest: gently_raw::manifest_digest(&manifest).unwrap(),
        };
        let verified =
            VerifiedManifest::verify(&gently_raw::sign_manifest(manifest, &owner).unwrap(), &pin)
                .unwrap();
        let context = RawContext {
            tenant_id: "personal".into(),
            device_id: "capture-host".into(),
            key_epoch: 1,
            raw_ref: gently_raw::new_raw_ref(),
            session_id: "session".into(),
            harness: "codex".into(),
            event: "UserPromptSubmit".into(),
        };
        let span_id = "0123456789abcdef";
        let object = gently_raw::seal(
            &verified,
            context.clone(),
            BTreeMap::from([("gently.prompt".into(), "private fixture".into())]),
            BTreeMap::from([("gently.prompt".into(), vec![span_id.into()])]),
        )
        .unwrap();
        let row = SpanRow {
            span_id: span_id.into(),
            trace_id: "trace".into(),
            parent_span_id: None,
            name: "turn:1".into(),
            kind: 1,
            start_unix_nano: "1".into(),
            end_unix_nano: Some("2".into()),
            status: 1,
            session_id: Some("session".into()),
            harness: Some("codex".into()),
            tool_name: None,
            tool_use_id: None,
            turn_id: None,
            effective_start_unix_nano: None,
            effective_end_unix_nano: None,
            resource_json: Some(
                json!([
                    {"key":"gently.tenant_id","value":{"stringValue":"personal"}},
                    {"key":"gently.device_id","value":{"stringValue":"capture-host"}}
                ])
                .to_string(),
            ),
            attrs_json: Some(
                json!([
                    {"key":"gently.event","value":{"stringValue":"Stop"}},
                    {"key":"gently.prompt.raw_ref","value":{"stringValue":context.raw_ref}}
                ])
                .to_string(),
            ),
        };
        (object, ReaderIdentities::from_native(vec![identity]), row)
    }

    #[test]
    fn policy_expiry_and_warning_boundaries_are_exact() {
        let now = 100;
        let week = 7 * 24 * 3600;
        assert_eq!(PolicyState::at(now - 1, now), PolicyState::Expired(now - 1));
        assert_eq!(PolicyState::at(now, now), PolicyState::Expired(now));
        assert_eq!(
            PolicyState::at(now + 1, now),
            PolicyState::ExpiringSoon(now + 1)
        );
        assert_eq!(
            PolicyState::at(now + week, now),
            PolicyState::ExpiringSoon(now + week)
        );
        assert_eq!(
            PolicyState::at(now + week + 1, now),
            PolicyState::Valid(now + week + 1)
        );
        assert_eq!(PolicyState::at(u64::MAX, 0), PolicyState::Valid(u64::MAX));
        assert_eq!(PolicyState::Expired(now).expires(), Some(now));
        assert_eq!(PolicyState::Disabled.expires(), None);
    }

    #[test]
    fn completed_row_resolves_open_event_content_using_authenticated_span_binding() {
        let (object, identities, mut row) = fixture();
        resolve_row("personal", &mut row, &object, &identities).unwrap();
        let attrs: Value = serde_json::from_str(row.attrs_json.as_deref().unwrap()).unwrap();
        assert!(attrs
            .as_array()
            .unwrap()
            .iter()
            .any(|attr| attr["key"] == "gently.prompt"
                && attr["value"]["stringValue"] == "private fixture"));
    }

    #[test]
    fn hydration_preserves_literal_private_json_keys() {
        let (object, identities, mut row) = fixture();
        let mut attrs = crate::json_fidelity::parse(row.attrs_json.as_deref().unwrap()).unwrap();
        let literal = json!({
            "key": "gently.synthetic_metadata",
            "value": {"$serde_json::private::Number": "literal-key"}
        });
        attrs.as_array_mut().unwrap().push(literal.clone());
        row.attrs_json = Some(attrs.to_string());
        resolve_row("personal", &mut row, &object, &identities).unwrap();
        let resolved = crate::json_fidelity::parse(row.attrs_json.as_deref().unwrap()).unwrap();
        assert!(resolved.as_array().unwrap().contains(&literal));
    }

    #[test]
    fn hydration_rejects_swapped_span_tenant_device_and_reader_without_mutating_row() {
        let (object, identities, row) = fixture();
        let mut wrong_span = row.clone();
        wrong_span.span_id = "fedcba9876543210".into();
        let before = wrong_span.attrs_json.clone();
        assert!(resolve_row("personal", &mut wrong_span, &object, &identities).is_err());
        assert_eq!(wrong_span.attrs_json, before);
        let mut wrong_tenant = row.clone();
        assert!(resolve_row("other", &mut wrong_tenant, &object, &identities).is_err());
        let mut wrong_device = row.clone();
        wrong_device.resource_json = wrong_device
            .resource_json
            .map(|json| json.replace("capture-host", "different-host"));
        assert!(resolve_row("personal", &mut wrong_device, &object, &identities).is_err());
        let stranger = ReaderIdentities::from_native(vec![gently_raw::generate_device_identity()]);
        assert!(resolve_row("personal", &mut row.clone(), &object, &stranger).is_err());
    }

    #[test]
    fn raw_reference_requests_reject_unknown_fields_and_malformed_refs() {
        let (_, _, mut row) = fixture();
        row.attrs_json = Some(json!([{"key":"unknown.raw_ref","value":{"stringValue":"00000000000000000000000000000000"}}]).to_string());
        assert!(row_references(&row).is_err());
        row.attrs_json = Some(
            json!([{"key":"gently.prompt.raw_ref","value":{"stringValue":"../../fixture"}}])
                .to_string(),
        );
        assert!(row_references(&row).is_err());
    }

    #[test]
    fn extract_field_supports_antigravity_camel_case_and_nested_tool_call() {
        let pre_inv = json!({
            "hookEventName": "PreInvocation",
            "conversationId": "c1",
            "lastUserInput": "private antigravity prompt"
        });
        assert_eq!(
            extract_field(&pre_inv, "gently.prompt").unwrap().as_deref(),
            Some("private antigravity prompt")
        );

        let post_tool = json!({
            "hookEventName": "PostToolUse",
            "conversationId": "c1",
            "toolCall": {"id": "call_1", "name": "run_command", "args": {"CommandLine": "echo hi"}},
            "result": "Command exited with code 0.",
            "error": "private error"
        });
        assert_eq!(
            extract_field(&post_tool, "gently.tool_input")
                .unwrap()
                .as_deref(),
            Some(r#"{"CommandLine":"echo hi"}"#)
        );
        assert_eq!(
            extract_field(&post_tool, "gently.tool_response")
                .unwrap()
                .as_deref(),
            Some("Command exited with code 0.")
        );
        assert_eq!(
            extract_field(&post_tool, "gently.error")
                .unwrap()
                .as_deref(),
            Some("private error")
        );
    }
}
