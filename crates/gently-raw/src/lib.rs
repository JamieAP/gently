//! Device-only age encryption and locally pinned recipient policy.
//!
//! Captures use native public post-quantum (`age1pq1...`, `age1tagpq1...`) or
//! legacy classic (`age1...`, `age1tag1...`) recipients only. They never invoke
//! plugins or access reader identities. Identity access is restricted to the
//! explicit reader/owner commands. Cloud storage is not a trust root: manifests
//! must verify against a locally enrolled owner key and remembered epoch.
//!
//! Age authenticates ciphertext and the inner event/field bindings. It does not
//! prove which capture host created an object; recipient public keys are public,
//! and a malicious server can fabricate or replay entire objects. Authentication
//! and authorization remain separate from this confidentiality boundary.

pub use age::secrecy::ExposeSecret;
use age::secrecy::SecretString;
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::Signer;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::{Zeroize, Zeroizing};

pub mod enrollment;
mod private_prompt;
mod se_plugin;
pub use private_prompt::prompt_reader_passphrase;
pub use se_plugin::{BulkFileKey, BulkStanzas};

pub const VERSION: u32 = 1;
pub const MAX_PLAINTEXT_BYTES: usize = 256 * 1024;
pub const MAX_CIPHERTEXT_BYTES: usize = 512 * 1024;
/// Maximum plaintext bytes for a single age-sealed binary blob (e.g. vector shard).
pub const MAX_SEALED_BLOB_PLAINTEXT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum ciphertext bytes for a single age-sealed binary blob.
pub const MAX_SEALED_BLOB_CIPHERTEXT_BYTES: usize = 5 * 1024 * 1024;
/// Maximum objects decrypted in a single batch query call.
pub const MAX_BATCH_OBJECTS: usize = 1024;
/// Maximum object headers unwrapped in a single local bulk-indexing session.
pub const MAX_BULK_INDEX_OBJECTS: usize = 25_000;
/// Safe upper bound for phase-1 SE stanza request bytes in one bulk-indexing session.
pub const MAX_BULK_SESSION_REQUEST_BYTES: usize = se_plugin::MAX_BULK_SESSION_REQUEST_BYTES;
/// Maximum complete raw event envelope accepted by chunked capture.
pub const MAX_CHUNKED_BYTES: usize = 8 * 1024 * 1024;
const MAX_AGE_HEADER_BYTES: usize = 128 * 1024;
const MAX_AGE_STANZAS: usize = 128;
const RAW_CHUNK_BYTES: usize = 128 * 1024;
const CHUNK_DATA_FIELD: &str = "gently.chunk_data";
const CHUNK_MANIFEST_FIELD: &str = "gently.chunk_manifest";
const MAX_IDENTITY_BYTES: usize = 64 * 1024;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const READER_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const MANIFEST_DOMAIN: &[u8] = b"gently.recipient-manifest.v1\0";
pub struct ReaderIdentities {
    native: Vec<Box<dyn age::Identity + Send + Sync>>,
    external: Option<se_plugin::Plugin>,
}
impl ReaderIdentities {
    pub fn from_native(identities: Vec<DeviceIdentity>) -> Self {
        Self {
            native: identities.into_iter().map(|id| Box::new(id) as _).collect(),
            external: None,
        }
    }

    pub fn has_native(&self) -> bool {
        !self.native.is_empty()
    }
}
fn trusted_binary_path(path: &Path) -> bool {
    use std::path::Component;
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    if path.file_name().and_then(|name| name.to_str()) != Some("age-plugin-se") {
        return false;
    }
    READER_PATH
        .split(':')
        .any(|directory| path.parent() == Some(Path::new(directory)))
        || path.starts_with("/opt/homebrew/Cellar")
        || path.starts_with("/usr/local/Cellar")
}

fn trusted_program(name: &str) -> Result<PathBuf> {
    for directory in READER_PATH.split(':') {
        let candidate = Path::new(directory).join(name);
        if candidate.is_file() {
            let canonical = candidate.canonicalize()?;
            if !trusted_binary_path(&canonical) {
                return Err(Error::Invalid(
                    "secure enclave plugin resolves outside trusted installation directories",
                ));
            }
            return Ok(canonical);
        }
    }
    Err(Error::Invalid(
        "install age-plugin-se in a system or Homebrew bin directory",
    ))
}

fn kill_reader(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // Child was placed in its own process group before exec. Stop the CLI,
        // plugin and any pinentry child together so pipes cannot outlive timeout.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
/// A native software age recipient: post-quantum hybrid (`age1pq1...`,
/// ML-KEM-768 + X25519) for new enrollments, or classic X25519 (`age1...`)
/// for existing compatibility manifests.
#[derive(Clone)]
pub enum DeviceRecipient {
    Pq(age::pq::Recipient),
    #[allow(deprecated)]
    Classic(age::x25519::Recipient),
}

impl std::fmt::Display for DeviceRecipient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pq(recipient) => recipient.fmt(f),
            Self::Classic(recipient) => recipient.fmt(f),
        }
    }
}

impl std::fmt::Debug for DeviceRecipient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// A native software age identity: post-quantum hybrid (`AGE-SECRET-KEY-PQ-...`,
/// ML-KEM-768 + X25519) for new enrollments, or classic X25519
/// (`AGE-SECRET-KEY-1...`) for decrypting existing epochs.
#[derive(Clone)]
pub enum DeviceIdentity {
    Pq(age::pq::Identity),
    #[allow(deprecated)]
    Classic(age::x25519::Identity),
}

impl DeviceIdentity {
    /// Generate a new post-quantum hybrid (`ML-KEM-768 + X25519`) software identity.
    pub fn generate() -> Self {
        Self::Pq(age::pq::Identity::generate())
    }

    /// Generate a legacy classic X25519 identity (compatibility tests only).
    #[allow(deprecated)]
    pub fn generate_classic() -> Self {
        Self::Classic(age::x25519::Identity::generate())
    }

    /// Return the corresponding public recipient.
    pub fn to_public(&self) -> DeviceRecipient {
        match self {
            Self::Pq(identity) => DeviceRecipient::Pq(identity.to_public()),
            Self::Classic(identity) => DeviceRecipient::Classic(identity.to_public()),
        }
    }

    /// Serialize this secret identity as a Bech32 age secret key line.
    pub fn to_string(&self) -> SecretString {
        match self {
            Self::Pq(identity) => identity.to_string(),
            Self::Classic(identity) => identity.to_string(),
        }
    }
}

impl std::str::FromStr for DeviceIdentity {
    type Err = &'static str;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        if let Ok(identity) = s.parse::<age::pq::Identity>() {
            return Ok(Self::Pq(identity));
        }
        #[allow(deprecated)]
        if let Ok(identity) = s.parse::<age::x25519::Identity>() {
            return Ok(Self::Classic(identity));
        }
        Err("invalid age software identity")
    }
}

impl age::Identity for DeviceIdentity {
    fn unwrap_stanza(
        &self,
        stanza: &age_core::format::Stanza,
    ) -> Option<std::result::Result<age_core::format::FileKey, age::DecryptError>> {
        match self {
            Self::Pq(identity) => identity.unwrap_stanza(stanza),
            Self::Classic(identity) => identity.unwrap_stanza(stanza),
        }
    }

    fn unwrap_stanzas(
        &self,
        stanzas: &[age_core::format::Stanza],
    ) -> Option<std::result::Result<age_core::format::FileKey, age::DecryptError>> {
        match self {
            Self::Pq(identity) => identity.unwrap_stanzas(stanzas),
            Self::Classic(identity) => identity.unwrap_stanzas(stanzas),
        }
    }
}

/// Generate a post-quantum hybrid (`ML-KEM-768 + X25519`) age device identity
/// for enrolled software readers and workspaces.
pub fn generate_device_identity() -> DeviceIdentity {
    DeviceIdentity::generate()
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid raw encryption data: {0}")]
    Invalid(&'static str),
    /// Data larger than its fixed limit. The display text keeps the former
    /// `Invalid` wording; callers classify on the variant, never the message.
    #[error("invalid raw encryption data: {0} exceeds size limit")]
    Oversized(&'static str),
    #[error("raw encryption operation failed: {0}")]
    Crypto(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Recipient {
    pub device_id: String,
    pub key_id: String,
    pub recipient: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub tenant_id: String,
    pub key_epoch: u64,
    pub expires_unix_secs: u64,
    pub readers: Vec<Recipient>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SignedManifest {
    pub manifest: Manifest,
    pub signature_b64: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TrustPin {
    pub tenant_id: String,
    pub owner_verify_key_b64: String,
    pub min_epoch: u64,
    pub manifest_digest: String,
}

pub fn manifest_digest(manifest: &Manifest) -> Result<String> {
    Ok(blake3::hash(&manifest_signing_bytes(manifest)?)
        .to_hex()
        .to_string())
}

pub struct VerifiedManifest(Manifest);
impl VerifiedManifest {
    pub fn verify(signed: &SignedManifest, pin: &TrustPin) -> Result<Self> {
        Self::verify_at(signed, pin, now_unix_secs()?)
    }
    pub fn verify_at(signed: &SignedManifest, pin: &TrustPin, now_unix_secs: u64) -> Result<Self> {
        validate_manifest(&signed.manifest)?;
        if pin.tenant_id != signed.manifest.tenant_id {
            return Err(Error::Invalid(
                "manifest tenant differs from local trust pin",
            ));
        }
        if pin.min_epoch == 0 || signed.manifest.key_epoch < pin.min_epoch {
            return Err(Error::Invalid(
                "manifest epoch is older than local trust pin",
            ));
        }
        if pin.manifest_digest.len() != 64
            || !pin
                .manifest_digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::Invalid(
                "local trust pin has an invalid manifest digest",
            ));
        }
        if signed.manifest.key_epoch == pin.min_epoch
            && manifest_digest(&signed.manifest)? != pin.manifest_digest
        {
            return Err(Error::Invalid(
                "same-epoch manifest differs from locally enrolled policy",
            ));
        }
        if signed.manifest.expires_unix_secs <= now_unix_secs {
            return Err(Error::Invalid(
                "recipient manifest expired; enroll refreshed policy locally",
            ));
        }
        let key_bytes = STANDARD
            .decode(&pin.owner_verify_key_b64)
            .map_err(|_| Error::Invalid("invalid owner verification key"))?;
        let key_array = key_bytes
            .as_slice()
            .try_into()
            .map_err(|_| Error::Invalid("invalid owner verification key"))?;
        let key = ed25519_dalek::VerifyingKey::from_bytes(key_array)
            .map_err(|_| Error::Invalid("invalid owner verification key"))?;
        let signature_bytes = STANDARD
            .decode(&signed.signature_b64)
            .map_err(|_| Error::Invalid("invalid manifest signature"))?;
        let signature = ed25519_dalek::Signature::from_slice(&signature_bytes)
            .map_err(|_| Error::Invalid("invalid manifest signature"))?;
        key.verify_strict(&manifest_signing_bytes(&signed.manifest)?, &signature)
            .map_err(|_| Error::Invalid("manifest signature does not match pinned owner"))?;
        Ok(Self(signed.manifest.clone()))
    }
    pub fn manifest(&self) -> &Manifest {
        &self.0
    }
}

pub struct OwnerKey(ed25519_dalek::SigningKey);
impl OwnerKey {
    pub fn generate() -> Self {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(seed.as_mut()).expect("OS cryptographic RNG unavailable");
        Self(ed25519_dalek::SigningKey::from_bytes(&seed))
    }
    pub fn from_secret_bytes(bytes: &[u8]) -> Result<Self> {
        let bytes: &[u8; 32] = bytes
            .try_into()
            .map_err(|_| Error::Invalid("invalid owner key length"))?;
        Ok(Self(ed25519_dalek::SigningKey::from_bytes(bytes)))
    }
    /// For immediate in-memory encryption only; never persist the returned bytes.
    pub fn secret_bytes(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(self.0.to_bytes().to_vec())
    }
    pub fn verification_key_b64(&self) -> String {
        STANDARD.encode(self.0.verifying_key().as_bytes())
    }
}
pub fn sign_manifest(manifest: Manifest, key: &OwnerKey) -> Result<SignedManifest> {
    validate_manifest(&manifest)?;
    let signature = key.0.sign(&manifest_signing_bytes(&manifest)?);
    Ok(SignedManifest {
        manifest,
        signature_b64: STANDARD.encode(signature.to_bytes()),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RawContext {
    pub tenant_id: String,
    pub device_id: String,
    pub key_epoch: u64,
    pub raw_ref: String,
    pub session_id: String,
    pub harness: String,
    pub event: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RawObject {
    pub version: u32,
    pub context: RawContext,
    pub ciphertext_b64: String,
}
impl RawObject {
    /// Check the public envelope and complete age header without a private key.
    /// Payload authentication requires `open` on an explicitly enrolled reader.
    pub fn validate(&self) -> Result<()> {
        if self.version != VERSION {
            return Err(Error::Invalid("unsupported raw object version"));
        }
        validate_context(&self.context)?;
        let bytes = decode_ciphertext(&self.ciphertext_b64)?;
        let _ = decryptor(&bytes)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RawPayload {
    pub version: u32,
    pub context: RawContext,
    pub fields: BTreeMap<String, String>,
    pub bindings: BTreeMap<String, Vec<String>>,
}
impl Drop for RawPayload {
    fn drop(&mut self) {
        for value in self.fields.values_mut() {
            value.zeroize();
        }
    }
}

/// Authenticated, encrypted manifest for a multi-object raw event. The
/// manifest itself is stored as a normal small `RawObject`; each listed part
/// is another independently encrypted normal-size object.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RawChunkManifest {
    pub version: u32,
    pub total_bytes: usize,
    pub checksum: String,
    pub chunks: Vec<RawChunkDescriptor>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RawChunkDescriptor {
    pub index: usize,
    pub raw_ref: String,
    pub bytes: usize,
    pub checksum: String,
}

pub fn new_raw_ref() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn random_hex_id() -> Result<String> {
    Ok(new_raw_ref())
}

pub fn seal(
    manifest: &VerifiedManifest,
    context: RawContext,
    fields: BTreeMap<String, String>,
    bindings: BTreeMap<String, Vec<String>>,
) -> Result<RawObject> {
    let payload = RawPayload {
        version: VERSION,
        context: context.clone(),
        fields,
        bindings,
    };
    validate_context(&context)?;
    if context.tenant_id != manifest.0.tenant_id || context.key_epoch != manifest.0.key_epoch {
        return Err(Error::Invalid(
            "capture context does not match recipient manifest",
        ));
    }
    if manifest.0.expires_unix_secs <= now_unix_secs()? {
        return Err(Error::Invalid(
            "recipient manifest expired; enroll refreshed policy locally",
        ));
    }
    validate_payload(&payload)?;
    let bytes = encode_payload_zeroizing(&payload)?;
    let recipients: Vec<String> = manifest
        .0
        .readers
        .iter()
        .map(|r| r.recipient.clone())
        .collect();
    let object = RawObject {
        version: VERSION,
        context,
        ciphertext_b64: encrypt_bytes(&recipients, &bytes)?,
    };
    object.validate()?;
    Ok(object)
}

/// Seal one raw payload, splitting only when it exceeds the ordinary object
/// limit. The returned order is chunk objects first and the encrypted manifest
/// last, so a durable store can preserve dependency order before metadata.
pub fn seal_chunked(
    manifest: &VerifiedManifest,
    context: RawContext,
    fields: BTreeMap<String, String>,
    bindings: BTreeMap<String, Vec<String>>,
) -> Result<Vec<RawObject>> {
    let payload = RawPayload {
        version: VERSION,
        context: context.clone(),
        fields,
        bindings,
    };
    validate_context(&context)?;
    if context.tenant_id != manifest.0.tenant_id || context.key_epoch != manifest.0.key_epoch {
        return Err(Error::Invalid(
            "capture context does not match recipient manifest",
        ));
    }
    validate_payload(&payload)?;
    let serialized = encode_payload_zeroizing(&payload)?;
    if serialized.len() <= MAX_PLAINTEXT_BYTES {
        return Ok(vec![seal_payload(manifest, context, payload)?]);
    }
    if serialized.len() > MAX_CHUNKED_BYTES {
        return Err(Error::Oversized("chunked raw payload"));
    }
    if manifest.0.expires_unix_secs <= now_unix_secs()? {
        return Err(Error::Invalid(
            "recipient manifest expired; enroll refreshed policy locally",
        ));
    }

    let span_ids: Vec<String> = payload
        .bindings
        .values()
        .flatten()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if span_ids.len() > 256 {
        return Err(Error::Invalid(
            "chunked raw payload exceeds maximum span bindings",
        ));
    }
    let mut objects = Vec::new();
    let mut descriptors = Vec::new();
    for (index, bytes) in serialized.chunks(RAW_CHUNK_BYTES).enumerate() {
        let raw_ref = new_raw_ref();
        let checksum = blake3::hash(bytes).to_hex().to_string();
        let chunk_context = RawContext {
            raw_ref: raw_ref.clone(),
            ..context.clone()
        };
        let chunk_fields = BTreeMap::from([(CHUNK_DATA_FIELD.to_owned(), STANDARD.encode(bytes))]);
        let chunk_bindings = if span_ids.is_empty() {
            BTreeMap::new()
        } else {
            BTreeMap::from([(CHUNK_DATA_FIELD.to_owned(), span_ids.clone())])
        };
        objects.push(seal(manifest, chunk_context, chunk_fields, chunk_bindings)?);
        descriptors.push(RawChunkDescriptor {
            index,
            raw_ref,
            bytes: bytes.len(),
            checksum,
        });
    }
    let chunk_manifest = RawChunkManifest {
        version: VERSION,
        total_bytes: serialized.len(),
        checksum: blake3::hash(&serialized).to_hex().to_string(),
        chunks: descriptors,
    };
    let manifest_fields = BTreeMap::from([(
        CHUNK_MANIFEST_FIELD.to_owned(),
        serde_json::to_string(&chunk_manifest)
            .map_err(|_| Error::Invalid("raw chunk manifest cannot be encoded"))?,
    )]);
    let manifest_bindings = if span_ids.is_empty() {
        BTreeMap::new()
    } else {
        BTreeMap::from([(CHUNK_MANIFEST_FIELD.to_owned(), span_ids)])
    };
    objects.push(seal(manifest, context, manifest_fields, manifest_bindings)?);
    Ok(objects)
}

fn seal_payload(
    manifest: &VerifiedManifest,
    context: RawContext,
    payload: RawPayload,
) -> Result<RawObject> {
    validate_context(&context)?;
    if context.tenant_id != manifest.0.tenant_id || context.key_epoch != manifest.0.key_epoch {
        return Err(Error::Invalid(
            "capture context does not match recipient manifest",
        ));
    }
    if manifest.0.expires_unix_secs <= now_unix_secs()? {
        return Err(Error::Invalid(
            "recipient manifest expired; enroll refreshed policy locally",
        ));
    }
    let bytes = encode_payload_zeroizing(&payload)?;
    let recipients: Vec<String> = manifest
        .0
        .readers
        .iter()
        .map(|reader| reader.recipient.clone())
        .collect();
    let object = RawObject {
        version: VERSION,
        context,
        ciphertext_b64: encrypt_bytes(&recipients, &bytes)?,
    };
    object.validate()?;
    Ok(object)
}

fn json_escaped_extra(s: &str) -> usize {
    s.bytes()
        .map(|b| match b {
            b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 1,
            0..=0x1f => 5,
            _ => 0,
        })
        .sum()
}

fn encode_payload_zeroizing(payload: &RawPayload) -> Result<Zeroizing<Vec<u8>>> {
    let field_bytes: usize = payload
        .fields
        .iter()
        .map(|(k, v)| {
            k.len()
                .saturating_add(v.len())
                .saturating_add(json_escaped_extra(v))
                .saturating_add(16)
        })
        .sum();
    let binding_bytes: usize = payload
        .bindings
        .iter()
        .map(|(k, spans)| {
            k.len()
                .saturating_add(
                    spans
                        .iter()
                        .map(|s| s.len().saturating_add(4))
                        .sum::<usize>(),
                )
                .saturating_add(16)
        })
        .sum();
    let context_bytes = payload
        .context
        .tenant_id
        .len()
        .saturating_add(payload.context.device_id.len())
        .saturating_add(payload.context.raw_ref.len())
        .saturating_add(payload.context.session_id.len())
        .saturating_add(json_escaped_extra(&payload.context.session_id))
        .saturating_add(payload.context.harness.len())
        .saturating_add(json_escaped_extra(&payload.context.harness))
        .saturating_add(payload.context.event.len())
        .saturating_add(json_escaped_extra(&payload.context.event))
        .saturating_add(256);
    let cap = field_bytes
        .saturating_add(binding_bytes)
        .saturating_add(context_bytes)
        .saturating_add(512);
    let mut bytes = Zeroizing::new(Vec::with_capacity(cap));
    serde_json::to_writer(&mut *bytes, payload)
        .map_err(|_| Error::Invalid("raw payload cannot be encoded"))?;
    Ok(bytes)
}

/// Return the authenticated chunk descriptors from a decrypted manifest
/// payload, or `None` for the legacy single-object payload format.
pub fn chunk_manifest(payload: &RawPayload) -> Result<Option<RawChunkManifest>> {
    let Some(value) = payload.fields.get(CHUNK_MANIFEST_FIELD) else {
        return Ok(None);
    };
    if payload.fields.len() != 1 {
        return Err(Error::Invalid(
            "raw chunk manifest contains unexpected fields",
        ));
    }
    let manifest: RawChunkManifest =
        serde_json::from_str(value).map_err(|_| Error::Invalid("raw chunk manifest is invalid"))?;
    validate_chunk_manifest(&manifest)?;
    if manifest
        .chunks
        .iter()
        .any(|chunk| chunk.raw_ref == payload.context.raw_ref)
    {
        return Err(Error::Invalid("raw chunk manifest cannot reference itself"));
    }
    Ok(Some(manifest))
}

/// Reassemble and authenticate all decrypted pieces against their encrypted
/// manifest. Missing, duplicated, reordered, oversized or changed pieces fail
/// explicitly; callers must not return a partial event.
pub fn assemble_chunked(
    manifest_payload: &RawPayload,
    chunks: &[RawPayload],
) -> Result<RawPayload> {
    let refs: Vec<&RawPayload> = chunks.iter().collect();
    assemble_chunked_refs(manifest_payload, &refs)
}

/// Borrowed variant of [`assemble_chunked`] so callers can verify chunks and
/// manifest checksums before moving or removing chunks from an untrusted map.
pub fn assemble_chunked_refs(
    manifest_payload: &RawPayload,
    chunks: &[&RawPayload],
) -> Result<RawPayload> {
    if manifest_payload.fields.len() != 1 {
        return Err(Error::Invalid("raw chunk manifest has unexpected fields"));
    }
    let manifest =
        chunk_manifest(manifest_payload)?.ok_or(Error::Invalid("raw chunk manifest is missing"))?;
    if chunks.len() != manifest.chunks.len() {
        return Err(Error::Invalid("raw chunk set is incomplete"));
    }
    let mut output = Zeroizing::new(Vec::with_capacity(manifest.total_bytes));
    for (descriptor, &payload) in manifest.chunks.iter().zip(chunks) {
        if payload.fields.len() != 1
            || payload.context.tenant_id != manifest_payload.context.tenant_id
            || payload.context.device_id != manifest_payload.context.device_id
            || payload.context.key_epoch != manifest_payload.context.key_epoch
            || payload.context.session_id != manifest_payload.context.session_id
            || payload.context.harness != manifest_payload.context.harness
            || payload.context.event != manifest_payload.context.event
            || payload.context.raw_ref != descriptor.raw_ref
        {
            return Err(Error::Invalid("raw chunk context does not match manifest"));
        }
        let encoded = payload
            .fields
            .get(CHUNK_DATA_FIELD)
            .ok_or(Error::Invalid("raw chunk data is missing"))?;
        let bytes = Zeroizing::new(
            STANDARD
                .decode(encoded)
                .map_err(|_| Error::Invalid("raw chunk encoding is invalid"))?,
        );
        if bytes.len() != descriptor.bytes
            || blake3::hash(&bytes).to_hex().as_str() != descriptor.checksum
        {
            return Err(Error::Invalid("raw chunk checksum does not match manifest"));
        }
        output.extend_from_slice(&bytes);
    }
    if output.len() != manifest.total_bytes
        || blake3::hash(&output).to_hex().as_str() != manifest.checksum
    {
        return Err(Error::Invalid("raw event checksum does not match manifest"));
    }
    let payload: RawPayload = serde_json::from_slice(&output)
        .map_err(|_| Error::Invalid("reassembled raw payload is invalid"))?;
    validate_payload(&payload)?;
    if payload.context != manifest_payload.context {
        return Err(Error::Invalid(
            "reassembled raw context does not match manifest",
        ));
    }
    Ok(payload)
}

fn validate_chunk_manifest(manifest: &RawChunkManifest) -> Result<()> {
    if manifest.version != VERSION
        || manifest.total_bytes == 0
        || manifest.total_bytes > MAX_CHUNKED_BYTES
        || manifest.chunks.is_empty()
        || manifest.chunks.len() > MAX_CHUNKED_BYTES.div_ceil(RAW_CHUNK_BYTES)
        || !valid_checksum(&manifest.checksum)
    {
        return Err(Error::Invalid(
            "raw chunk manifest exceeds supported limits",
        ));
    }
    let mut total = 0usize;
    let mut seen = HashSet::new();
    for (index, chunk) in manifest.chunks.iter().enumerate() {
        validate_raw_ref(&chunk.raw_ref)?;
        if chunk.index != index
            || chunk.bytes == 0
            || chunk.bytes > RAW_CHUNK_BYTES
            || !valid_checksum(&chunk.checksum)
            || !seen.insert(&chunk.raw_ref)
        {
            return Err(Error::Invalid("raw chunk manifest has invalid entries"));
        }
        total = total
            .checked_add(chunk.bytes)
            .filter(|total| *total <= MAX_CHUNKED_BYTES)
            .ok_or(Error::Invalid(
                "raw chunk manifest exceeds supported limits",
            ))?;
    }
    if total != manifest.total_bytes {
        return Err(Error::Invalid("raw chunk lengths do not match manifest"));
    }
    Ok(())
}

fn valid_checksum(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_raw_ref(value: &str) -> Result<()> {
    if value.len() != 32
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(Error::Invalid(
            "raw reference must be lowercase hexadecimal",
        ));
    }
    Ok(())
}

pub fn open(
    object: &RawObject,
    expected: &RawContext,
    identities: &ReaderIdentities,
) -> Result<RawPayload> {
    object.validate()?;
    validate_context(expected)?;
    if &object.context != expected {
        return Err(Error::Invalid(
            "raw object does not match requested event context",
        ));
    }
    let bytes = decrypt_bytes(&object.ciphertext_b64, identities, MAX_PLAINTEXT_BYTES)?;
    authenticated_payload(&bytes, expected)
}

/// Encrypt binary payload bytes to all recipients in a verified manifest.
/// Runs natively without touching reader keys or plugins.
pub fn seal_blob(manifest: &VerifiedManifest, plaintext: &[u8]) -> Result<Vec<u8>> {
    if manifest.0.expires_unix_secs <= now_unix_secs()? {
        return Err(Error::Invalid(
            "recipient manifest expired; enroll refreshed policy locally",
        ));
    }
    if plaintext.len() > MAX_SEALED_BLOB_PLAINTEXT_BYTES {
        return Err(Error::Oversized("sealed blob plaintext"));
    }
    let recipient_strs: Vec<String> = manifest
        .0
        .readers
        .iter()
        .map(|r| r.recipient.clone())
        .collect();
    let recipients = native_recipients(&recipient_strs)?;
    let encryptor =
        age::Encryptor::with_recipients(recipients.iter().map(|r| &**r as &dyn age::Recipient))
            .map_err(|_| Error::Crypto("could not wrap age file key"))?;
    let mut bytes = Vec::new();
    let mut writer = encryptor.wrap_output(&mut bytes)?;
    writer.write_all(plaintext)?;
    writer.finish()?;
    if bytes.len() > MAX_SEALED_BLOB_CIPHERTEXT_BYTES {
        return Err(Error::Oversized("sealed blob ciphertext"));
    }
    validate_sealed_blob_ciphertext(&bytes)?;
    Ok(bytes)
}

/// Open each object against its own context in one decryption batch, so a
/// hardware reader asks for user presence once per call, not once per object.
pub fn open_all(objects: &[&RawObject], identities: &ReaderIdentities) -> Result<Vec<RawPayload>> {
    let (payloads, _) = open_all_with_extra_blobs(objects, &[], 0, identities)?;
    Ok(payloads)
}

/// Combined batch result: opened raw payloads plus opened sealed binary blobs.
pub type OpenedBatch = (Vec<RawPayload>, Vec<Zeroizing<Vec<u8>>>);

/// Open `RawObject`s together with opaque age-sealed binary blobs in one
/// single decryption batch (so a hardware reader prompts for presence once).
pub fn open_all_with_extra_blobs(
    objects: &[&RawObject],
    extra_blobs: &[&[u8]],
    max_blob_bytes: usize,
    identities: &ReaderIdentities,
) -> Result<OpenedBatch> {
    if max_blob_bytes > MAX_SEALED_BLOB_PLAINTEXT_BYTES {
        return Err(Error::Invalid("decryption limit exceeds supported maximum"));
    }
    let total = objects
        .len()
        .checked_add(extra_blobs.len())
        .ok_or(Error::Oversized("raw decryption batch"))?;
    if total > MAX_BATCH_OBJECTS {
        return Err(Error::Oversized("raw decryption batch"));
    }
    let decoded_objects: Vec<Vec<u8>> = objects
        .iter()
        .map(|object| validate_and_decode_object(object))
        .collect::<Result<Vec<_>>>()?;
    for blob in extra_blobs {
        validate_sealed_blob_ciphertext(blob)?;
    }
    let mut items: Vec<(&[u8], usize)> = Vec::with_capacity(total);
    for bytes in &decoded_objects {
        items.push((bytes.as_slice(), MAX_PLAINTEXT_BYTES));
    }
    for blob in extra_blobs {
        items.push((*blob, max_blob_bytes));
    }
    let mut plaintexts = decrypt_all_raw(&items, identities)?;
    let blob_plaintexts = plaintexts.split_off(objects.len());
    let payloads = plaintexts
        .iter()
        .zip(objects)
        .map(|(bytes, object)| authenticated_payload(bytes, &object.context))
        .collect::<Result<Vec<_>>>()?;
    Ok((payloads, blob_plaintexts))
}

fn authenticated_payload(bytes: &[u8], expected: &RawContext) -> Result<RawPayload> {
    let payload: RawPayload = serde_json::from_slice(bytes)
        .map_err(|_| Error::Invalid("decrypted raw payload is invalid"))?;
    validate_payload(&payload)?;
    if &payload.context != expected {
        return Err(Error::Invalid(
            "authenticated raw context does not match requested event",
        ));
    }
    Ok(payload)
}

/// Encrypt small secrets immediately in memory. Recipient parsing is native:
/// capture and key-generation paths never execute a plugin or prompt for keys.
pub fn encrypt_bytes(recipients: &[String], plaintext: &[u8]) -> Result<String> {
    if plaintext.len() > MAX_PLAINTEXT_BYTES {
        return Err(Error::Oversized("plaintext"));
    }
    let recipients = native_recipients(recipients)?;
    let encryptor =
        age::Encryptor::with_recipients(recipients.iter().map(|r| &**r as &dyn age::Recipient))
            .map_err(|_| Error::Crypto("could not wrap age file key"))?;
    let mut bytes = Vec::new();
    let mut writer = encryptor.wrap_output(&mut bytes)?;
    writer.write_all(plaintext)?;
    writer.finish()?;
    if bytes.len() > MAX_CIPHERTEXT_BYTES {
        return Err(Error::Oversized("ciphertext"));
    }
    Ok(STANDARD.encode(bytes))
}

pub fn decrypt_bytes(
    ciphertext_b64: &str,
    identities: &ReaderIdentities,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    decrypt_all(&[ciphertext_b64], identities, max_bytes)?
        .pop()
        .ok_or(Error::Crypto("reader could not decrypt ciphertext"))
}

/// All-or-nothing batch decryption. A Secure Enclave reader unwraps every file
/// key in one plugin session; payloads are then authenticated natively.
pub fn decrypt_all(
    ciphertexts_b64: &[&str],
    identities: &ReaderIdentities,
    max_bytes: usize,
) -> Result<Vec<Zeroizing<Vec<u8>>>> {
    if max_bytes > MAX_PLAINTEXT_BYTES {
        return Err(Error::Invalid("decryption limit exceeds supported maximum"));
    }
    if ciphertexts_b64.len() > MAX_BATCH_OBJECTS {
        return Err(Error::Oversized("raw decryption batch"));
    }
    let ciphertexts = ciphertexts_b64
        .iter()
        .map(|ciphertext| decode_ciphertext(ciphertext))
        .collect::<Result<Vec<_>>>()?;
    let items: Vec<(&[u8], usize)> = ciphertexts
        .iter()
        .map(|bytes| (bytes.as_slice(), max_bytes))
        .collect();
    decrypt_all_raw(&items, identities)
}

/// All-or-nothing batch decryption for binary `age` blobs created by `seal_blob`.
pub fn decrypt_blobs(
    ciphertexts: &[&[u8]],
    identities: &ReaderIdentities,
    max_bytes: usize,
) -> Result<Vec<Zeroizing<Vec<u8>>>> {
    if max_bytes > MAX_SEALED_BLOB_PLAINTEXT_BYTES {
        return Err(Error::Invalid("decryption limit exceeds supported maximum"));
    }
    if ciphertexts.len() > MAX_BATCH_OBJECTS {
        return Err(Error::Oversized("raw decryption batch"));
    }
    for blob in ciphertexts {
        validate_sealed_blob_ciphertext(blob)?;
    }
    let items: Vec<(&[u8], usize)> = ciphertexts.iter().map(|blob| (*blob, max_bytes)).collect();
    decrypt_all_raw(&items, identities)
}

fn decrypt_all_raw(
    items: &[(&[u8], usize)],
    identities: &ReaderIdentities,
) -> Result<Vec<Zeroizing<Vec<u8>>>> {
    if items.len() > MAX_BATCH_OBJECTS {
        return Err(Error::Oversized("raw decryption batch"));
    }
    for &(_, max_bytes) in items {
        if max_bytes > MAX_SEALED_BLOB_PLAINTEXT_BYTES {
            return Err(Error::Invalid("decryption limit exceeds supported maximum"));
        }
    }
    let native = |bytes: &[u8], limit: usize| {
        decrypt_native(
            bytes,
            identities.native.iter().map(|i| &**i as &dyn age::Identity),
            limit,
        )
    };
    let Some(plugin) = &identities.external else {
        return items
            .iter()
            .map(|&(bytes, limit)| match native(bytes, limit) {
                Ok(plaintext) => Ok(plaintext),
                Err(NativeDecryptError::NoMatchingKeys) => {
                    Err(Error::Crypto("reader could not decrypt ciphertext"))
                }
                Err(NativeDecryptError::Failed(error)) => Err(error),
            })
            .collect();
    };
    // Software identities in the same file need no prompt; only what they
    // lack a matching key for goes to the enclave. Real header/MAC/size errors
    // fail the batch here without triggering an enclave prompt.
    let mut plaintexts: Vec<Option<Zeroizing<Vec<u8>>>> = items
        .iter()
        .map(|&(bytes, limit)| match identities.native.is_empty() {
            true => Ok(None),
            false => match native(bytes, limit) {
                Ok(plaintext) => Ok(Some(plaintext)),
                Err(NativeDecryptError::NoMatchingKeys) => Ok(None),
                Err(NativeDecryptError::Failed(error)) => Err(error),
            },
        })
        .collect::<Result<_>>()?;
    let pending: Vec<usize> = (0..items.len())
        .filter(|&index| plaintexts[index].is_none())
        .collect();
    if !pending.is_empty() {
        let headers = pending
            .iter()
            .map(|&index| header_stanzas(items[index].0))
            .collect::<Result<Vec<_>>>()?;
        let keys = se_plugin::unwrap_file_keys(
            plugin,
            &headers,
            se_plugin::session_timeout(headers.len()),
        )?;
        for (&index, key) in pending.iter().zip(&keys) {
            plaintexts[index] = Some(decrypt_with(
                items[index].0,
                std::iter::once(key as &dyn age::Identity),
                items[index].1,
            )?);
        }
    }
    plaintexts
        .into_iter()
        .map(|plaintext| plaintext.ok_or(Error::Crypto("reader could not decrypt ciphertext")))
        .collect()
}

fn validate_and_decode_object(object: &RawObject) -> Result<Vec<u8>> {
    validate_context(&object.context)?;
    if object.version != VERSION {
        return Err(Error::Invalid("unsupported raw object version"));
    }
    if object.ciphertext_b64.is_empty() {
        return Err(Error::Invalid("raw object ciphertext is empty"));
    }
    let bytes = decode_ciphertext(&object.ciphertext_b64)?;
    let _ = decryptor(&bytes)?;
    Ok(bytes)
}

/// Validate a raw object and extract only its recipient header stanzas so large
/// semantic-indexing runs can unwrap up to `MAX_BULK_INDEX_OBJECTS` headers in
/// one Secure Enclave session without holding ciphertext payloads in RAM.
pub fn extract_bulk_stanzas(object: &RawObject) -> Result<BulkStanzas> {
    let bytes = validate_and_decode_object(object)?;
    Ok(BulkStanzas(header_stanzas(&bytes)?))
}

impl BulkStanzas {
    /// Estimate phase-1 wire bytes added to an `age-plugin-se` unwrap session.
    pub fn estimated_se_request_bytes(&self) -> usize {
        se_plugin::estimated_se_stanzas_request_bytes(&self.0)
    }
}

/// Unwrap all provided bulk headers in at most one Secure Enclave session.
/// Slots decryptable by native identities return `None` (opened natively later
/// with zero plugin interaction). Never persists or caches keys across calls.
pub fn unwrap_bulk_stanzas(
    headers: Vec<BulkStanzas>,
    identities: &ReaderIdentities,
) -> Result<Vec<Option<BulkFileKey>>> {
    if headers.len() > MAX_BULK_INDEX_OBJECTS {
        return Err(Error::Oversized("bulk stanza batch"));
    }
    if headers.is_empty() {
        return Ok(Vec::new());
    }
    let Some(plugin) = &identities.external else {
        if identities.native.is_empty() {
            return Err(Error::Crypto("no matching reader identity"));
        }
        return Ok((0..headers.len()).map(|_| None).collect());
    };
    let mut out: Vec<Option<BulkFileKey>> = (0..headers.len()).map(|_| None).collect();
    let mut pending_indices = Vec::new();
    let mut pending_stanzas = Vec::new();
    for (index, header) in headers.into_iter().enumerate() {
        let natively_handled = !identities.native.is_empty()
            && identities
                .native
                .iter()
                .any(|id| id.unwrap_stanzas(&header.0).is_some_and(|res| res.is_ok()));
        if !natively_handled {
            pending_indices.push(index);
            pending_stanzas.push(header.0);
        }
    }
    if !pending_stanzas.is_empty() {
        let keys = se_plugin::unwrap_file_keys(
            plugin,
            &pending_stanzas,
            se_plugin::bulk_session_timeout(pending_stanzas.len()),
        )?;
        for (index, key) in pending_indices.into_iter().zip(keys) {
            out[index] = Some(BulkFileKey(key));
        }
    }
    Ok(out)
}

/// Decrypt and authenticate one `RawObject` using an unwrapped `BulkFileKey` (if
/// hardware-wrapped) or the reader's native identities.
pub fn open_with_bulk_key(
    object: &RawObject,
    key: Option<&BulkFileKey>,
    identities: &ReaderIdentities,
) -> Result<RawPayload> {
    let bytes = validate_and_decode_object(object)?;
    let plaintext = match key {
        Some(file_key) => decrypt_with(
            &bytes,
            std::iter::once(&file_key.0 as &dyn age::Identity),
            MAX_PLAINTEXT_BYTES,
        )?,
        None => match decrypt_native(
            &bytes,
            identities.native.iter().map(|i| &**i as &dyn age::Identity),
            MAX_PLAINTEXT_BYTES,
        ) {
            Ok(plain) => plain,
            Err(NativeDecryptError::NoMatchingKeys) => {
                return Err(Error::Crypto("reader could not decrypt ciphertext"));
            }
            Err(NativeDecryptError::Failed(error)) => return Err(error),
        },
    };
    authenticated_payload(&plaintext, &object.context)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Fast linear pre-check for binary age headers before invoking `age::Decryptor`.
/// Bounds total header length to `MAX_AGE_HEADER_BYTES` (128 KiB) and stanza
/// count to `MAX_AGE_STANZAS` (128) so maliciously long headers cannot trigger
/// `Header::read`'s quadratic rescan.
pub fn validate_age_header_bounds(bytes: &[u8]) -> Result<()> {
    const V1_PREFIX: &[u8] = b"age-encryption.org/v1\n";
    if !bytes.starts_with(V1_PREFIX) {
        return Err(Error::Invalid("invalid age ciphertext header"));
    }
    let header_window = &bytes[..bytes.len().min(MAX_AGE_HEADER_BYTES)];
    // V1_PREFIX ends in `\n` at index `V1_PREFIX.len() - 1`.
    let start = V1_PREFIX.len() - 1;
    let footer_rel = find_subslice(&header_window[start..], b"\n--- ")
        .ok_or(Error::Invalid("invalid or oversized age ciphertext header"))?;
    let footer_line_start = start + footer_rel + 1;
    let footer_end_rel = header_window[footer_line_start..]
        .iter()
        .position(|&b| b == b'\n')
        .ok_or(Error::Invalid("invalid or oversized age ciphertext header"))?;
    let _footer_line_end = footer_line_start + footer_end_rel;
    let stanzas_region = &header_window[start..footer_line_start];
    let stanza_count = stanzas_region.windows(4).filter(|w| *w == b"\n-> ").count();
    if stanza_count == 0 || stanza_count > MAX_AGE_STANZAS {
        return Err(Error::Invalid("invalid age recipient stanza count"));
    }
    Ok(())
}

fn decryptor(bytes: &[u8]) -> Result<age::Decryptor<&[u8]>> {
    validate_age_header_bounds(bytes)?;
    let decryptor =
        age::Decryptor::new_buffered(bytes).map_err(|_| Error::Crypto("invalid age ciphertext"))?;
    if decryptor.is_scrypt() {
        return Err(Error::Invalid(
            "encrypted data requires enrolled public recipients",
        ));
    }
    Ok(decryptor)
}

fn header_stanzas(bytes: &[u8]) -> Result<Vec<age_core::format::Stanza>> {
    let recorder = se_plugin::StanzaRecorder::default();
    // The recorder never yields a key, so this always fails after the header.
    let _ = decryptor(bytes)?.decrypt(std::iter::once(&recorder as &dyn age::Identity));
    recorder.into_stanzas()
}

enum NativeDecryptError {
    NoMatchingKeys,
    Failed(Error),
}

fn decrypt_native<'a>(
    bytes: &[u8],
    identities: impl Iterator<Item = &'a dyn age::Identity>,
    max_bytes: usize,
) -> std::result::Result<Zeroizing<Vec<u8>>, NativeDecryptError> {
    let reader = match decryptor(bytes)
        .map_err(NativeDecryptError::Failed)?
        .decrypt(identities)
    {
        Ok(reader) => reader,
        Err(age::DecryptError::NoMatchingKeys) => return Err(NativeDecryptError::NoMatchingKeys),
        Err(_) => {
            return Err(NativeDecryptError::Failed(Error::Crypto(
                "ciphertext authentication failed",
            )));
        }
    };
    read_authenticated_plaintext(reader, max_bytes, bytes.len()).map_err(NativeDecryptError::Failed)
}

fn decrypt_with<'a>(
    bytes: &[u8],
    identities: impl Iterator<Item = &'a dyn age::Identity>,
    max_bytes: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    let reader = decryptor(bytes)?
        .decrypt(identities)
        .map_err(|_| Error::Crypto("reader could not decrypt ciphertext"))?;
    read_authenticated_plaintext(reader, max_bytes, bytes.len())
}

fn read_bounded_zeroizing(
    mut reader: impl Read,
    max_bytes: usize,
    capacity_hint: usize,
    oversized_err: Error,
    io_error_mapper: impl FnOnce(std::io::Error) -> Error,
) -> Result<Zeroizing<Vec<u8>>> {
    let cap = capacity_hint.max(1).min(max_bytes.saturating_add(1));
    let mut output = Zeroizing::new(Vec::with_capacity(cap));
    let mut buf = Zeroizing::new([0u8; 8192]);
    loop {
        let max_read = max_bytes
            .saturating_add(1)
            .saturating_sub(output.len())
            .min(buf.len());
        if max_read == 0 {
            return Err(oversized_err);
        }
        match reader.read(&mut buf[..max_read]) {
            Ok(0) => break,
            Ok(n) => {
                if output.len().saturating_add(n) > output.capacity() {
                    let next_cap = max_bytes.saturating_add(1);
                    let mut grown = Zeroizing::new(Vec::with_capacity(next_cap));
                    grown.extend_from_slice(&output);
                    output = grown;
                }
                output.extend_from_slice(&buf[..n]);
                if output.len() > max_bytes {
                    return Err(oversized_err);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(io_error_mapper(err)),
        }
    }
    Ok(output)
}

fn read_authenticated_plaintext(
    reader: impl Read,
    max_bytes: usize,
    capacity_hint: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    read_bounded_zeroizing(
        reader,
        max_bytes,
        capacity_hint,
        Error::Oversized("decrypted data"),
        |_| Error::Crypto("ciphertext authentication failed"),
    )
}

/// Explicit reader-only operation. Software identities require a private
/// terminal; no PINENTRY_PROGRAM or inherited-PATH program is used. Secure
/// Enclave identities use a trusted plugin child with a clean environment and
/// the plugin's normal biometric dialog, once per decryption batch. Returned
/// identities stay in this reader process's memory.
pub fn load_identities(path: &Path) -> Result<ReaderIdentities> {
    load_identities_with_callbacks(path, PrivateTerminalCallbacks)
}

/// Load an explicitly provisioned reader identity from an inherited file
/// descriptor. The caller owns the descriptor and must keep this process
/// private; bytes and unlocked software keys are never written to disk.
///
/// This uses the same validation and private-terminal passphrase policy as
/// `load_identities`. It is suitable for supervisors that hand an encrypted
/// identity to a long-lived query broker without exposing a pathname.
pub fn load_identities_from_reader(reader: impl Read) -> Result<ReaderIdentities> {
    load_identities_from_reader_with_callbacks(reader, PrivateTerminalCallbacks)
}

/// Dependency injection for explicit callers and synthetic tests, never hooks.
pub fn load_identities_with_passphrase(path: &Path, passphrase: &str) -> Result<ReaderIdentities> {
    load_identities_with_callbacks(
        path,
        PassphraseCallbacks(Arc::new(SecretString::from(passphrase))),
    )
}

/// A fresh software reader identity as (public recipient, secret identity
/// line). The secret is for a credential vault that injects it privately into
/// the serving exporter; it never belongs on disk or in a terminal.
pub fn generate_identity() -> (String, SecretString) {
    // Callers outside this crate expose the line through `ExposeSecret`.
    let identity = generate_device_identity();
    (identity.to_public().to_string(), identity.to_string())
}

pub fn generate_encrypted_identity(passphrase: &str) -> Result<(String, Vec<u8>)> {
    if passphrase.is_empty() {
        return Err(Error::Invalid("reader passphrase must not be empty"));
    }
    let identity = generate_device_identity();
    let recipient = identity.to_public().to_string();
    let plaintext = identity.to_string();
    let encryptor = age::Encryptor::with_user_passphrase(SecretString::from(passphrase));
    let mut encrypted = Vec::new();
    let mut writer = encryptor.wrap_output(&mut encrypted)?;
    writer.write_all(plaintext.expose_secret().as_bytes())?;
    writer.finish()?;
    Ok((recipient, encrypted))
}

fn open_regular_identity_file(path: &Path) -> Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::io::FromRawFd;

        let path_cstr = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| Error::Invalid("reader identity path is invalid"))?;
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
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(Error::Invalid("reader identity must be a regular file"));
        }
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(Error::Invalid(
                "reader identity must be owned by the current user",
            ));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(Error::Invalid(
                "reader identity permissions must not allow group or other access",
            ));
        }
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        if (flags & libc::O_NONBLOCK) != 0
            && unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) }
                < 0
        {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        std::fs::File::open(path).map_err(Into::into)
    }
}

fn load_identities_with_callbacks<C: age::Callbacks>(
    path: &Path,
    callbacks: C,
) -> Result<ReaderIdentities> {
    let bytes = read_bounded_zeroizing(
        open_regular_identity_file(path)?,
        MAX_IDENTITY_BYTES,
        MAX_IDENTITY_BYTES + 1,
        Error::Oversized("reader identity"),
        Error::Io,
    )?;
    load_identities_bytes(bytes, callbacks, path.to_str())
}

fn load_identities_from_reader_with_callbacks<C: age::Callbacks>(
    reader: impl Read,
    callbacks: C,
) -> Result<ReaderIdentities> {
    let bytes = read_bounded_zeroizing(
        reader,
        MAX_IDENTITY_BYTES,
        MAX_IDENTITY_BYTES + 1,
        Error::Oversized("reader identity"),
        Error::Io,
    )?;
    load_identities_bytes(bytes, callbacks, None)
}

fn load_identities_bytes<C: age::Callbacks>(
    bytes: Zeroizing<Vec<u8>>,
    callbacks: C,
    label: Option<&str>,
) -> Result<ReaderIdentities> {
    if bytes.len() > MAX_IDENTITY_BYTES {
        return Err(Error::Oversized("reader identity"));
    }
    let file = if bytes.starts_with(b"age-encryption.org/v1\n") {
        validate_age_header_bounds(&bytes)?;
        let decryptor = age::Decryptor::new_buffered(bytes.as_slice())
            .map_err(|_| Error::Crypto("invalid encrypted reader identity"))?;
        let encrypted = age::encrypted::EncryptedIdentity::new(decryptor, callbacks, Some(22))
            .ok_or(Error::Invalid(
                "encrypted reader identity must use a passphrase",
            ))?;
        encrypted
            .decrypt(label)
            .map_err(|_| Error::Crypto("could not unlock reader identity"))?
    } else if bytes.starts_with(b"-----BEGIN AGE ENCRYPTED FILE-----") {
        let reader = age::armor::ArmoredReader::new(bytes.as_slice());
        let decryptor = age::Decryptor::new_buffered(reader)
            .map_err(|_| Error::Crypto("invalid encrypted reader identity"))?;
        let encrypted = age::encrypted::EncryptedIdentity::new(decryptor, callbacks, Some(22))
            .ok_or(Error::Invalid(
                "encrypted reader identity must use a passphrase",
            ))?;
        encrypted
            .decrypt(label)
            .map_err(|_| Error::Crypto("could not unlock reader identity"))?
    } else {
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| Error::Invalid("invalid reader identity encoding"))?;
        let mut native: Vec<Box<dyn age::Identity + Send + Sync>> = Vec::new();
        let mut hardware = Vec::new();
        for line in text
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            if let Ok(identity) = line.parse::<DeviceIdentity>() {
                native.push(Box::new(identity));
            } else if let Ok(identity) = line.parse::<age::plugin::Identity>() {
                if identity.plugin() != "se" {
                    return Err(Error::Invalid(
                        "only enrolled Secure Enclave plugins are supported",
                    ));
                }
                hardware.push(Zeroizing::new(line.to_string()));
            } else {
                return Err(Error::Invalid("reader file contains non-identity data"));
            }
        }
        if !hardware.is_empty() {
            let _ = trusted_program("age-plugin-se")?;
            return Ok(ReaderIdentities {
                native,
                external: Some(se_plugin::Plugin {
                    program: None,
                    identities: hardware,
                }),
            });
        }
        if native.is_empty() {
            return Err(Error::Invalid("reader identity file is empty"));
        }
        return Ok(ReaderIdentities {
            native,
            external: None,
        });
    };
    // This API only converts native software identities after passphrase unlock.
    // Plugins never enter age's inherited-PATH subprocess implementation.
    file.write_recipients_file(std::io::sink()).map_err(|_| {
        Error::Invalid("encrypted software identity file must contain native reader keys")
    })?;
    let identities = file
        .into_identities()
        .map_err(|_| Error::Crypto("could not load reader identity plugin"))?;
    if identities.is_empty() {
        return Err(Error::Invalid("reader identity file is empty"));
    }
    Ok(ReaderIdentities {
        native: identities,
        external: None,
    })
}

#[derive(Clone)]
struct PassphraseCallbacks(Arc<SecretString>);
impl age::Callbacks for PassphraseCallbacks {
    fn display_message(&self, _: &str) {}
    fn confirm(&self, _: &str, _: &str, _: Option<&str>) -> Option<bool> {
        None
    }
    fn request_public_string(&self, _: &str) -> Option<String> {
        None
    }
    fn request_passphrase(&self, _: &str) -> Option<SecretString> {
        Some(SecretString::from(self.0.expose_secret()))
    }
}

#[derive(Clone, Copy)]
struct PrivateTerminalCallbacks;
impl age::Callbacks for PrivateTerminalCallbacks {
    fn display_message(&self, _: &str) {}
    fn confirm(&self, _: &str, _: &str, _: Option<&str>) -> Option<bool> {
        None
    }
    fn request_public_string(&self, _: &str) -> Option<String> {
        None
    }
    fn request_passphrase(&self, _: &str) -> Option<SecretString> {
        // rpassword reads /dev/tty independently of stdin. A software reader may
        // be an explicitly launched stdio process with an attached terminal.
        let has_private_terminal = std::io::stdin().is_terminal()
            || std::fs::File::open("/dev/tty").is_ok_and(|tty| tty.is_terminal());
        if !has_private_terminal {
            return None;
        }
        let passphrase = prompt_reader_passphrase("Reader passphrase: ").ok()?;
        if passphrase.is_empty() {
            return None;
        }
        Some(SecretString::from(passphrase.as_str()))
    }
}

fn native_recipients(values: &[String]) -> Result<Vec<Box<dyn age::Recipient>>> {
    if values.is_empty() || values.len() > 64 {
        return Err(Error::Invalid("recipient count must be between 1 and 64"));
    }
    let mut seen = HashSet::new();
    let mut has_pq = false;
    let mut has_classic = false;
    let parsed: Vec<Box<dyn age::Recipient>> = values
        .iter()
        .map(|value| {
            if !seen.insert(value) {
                return Err(Error::Invalid("duplicate recipient"));
            }
            if let Ok(recipient) = value.parse::<age::pq::Recipient>() {
                has_pq = true;
                return Ok(Box::new(recipient) as Box<dyn age::Recipient>);
            }
            if let Ok(recipient) = value.parse::<age::tagpq::Recipient>() {
                has_pq = true;
                return Ok(Box::new(recipient) as Box<dyn age::Recipient>);
            }
            // Classic X25519 and tagged recipients remain supported for
            // existing enrolled manifests; age forbids mixing them with PQ
            // recipients in the same encryption header.
            #[allow(deprecated)]
            if let Ok(recipient) = value.parse::<age::x25519::Recipient>() {
                has_classic = true;
                return Ok(Box::new(recipient) as Box<dyn age::Recipient>);
            }
            #[allow(deprecated)]
            if let Ok(recipient) = value.parse::<age::tag::Recipient>() {
                has_classic = true;
                return Ok(Box::new(recipient) as Box<dyn age::Recipient>);
            }
            Err(Error::Invalid(
                "reader recipient must be native age PQ (age1pq/age1tagpq) or classic (X25519/tag)",
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    if has_pq && has_classic {
        return Err(Error::Invalid(
            "manifest cannot mix post-quantum and classic age recipients",
        ));
    }
    Ok(parsed)
}

fn validate_manifest(manifest: &Manifest) -> Result<()> {
    if manifest.version != VERSION {
        return Err(Error::Invalid("unsupported manifest version"));
    }
    validate_id(&manifest.tenant_id)?;
    if manifest.key_epoch == 0
        || manifest.key_epoch > MAX_SAFE_INTEGER
        || manifest.expires_unix_secs == 0
        || manifest.expires_unix_secs > MAX_SAFE_INTEGER
    {
        return Err(Error::Invalid(
            "manifest epoch and expiry must be positive safe integers",
        ));
    }
    let mut devices = HashSet::new();
    let mut keys = HashSet::new();
    for reader in &manifest.readers {
        validate_id(&reader.device_id)?;
        validate_id(&reader.key_id)?;
        if !devices.insert(&reader.device_id) || !keys.insert(&reader.key_id) {
            return Err(Error::Invalid("duplicate reader device or key ID"));
        }
    }
    native_recipients(
        &manifest
            .readers
            .iter()
            .map(|r| r.recipient.clone())
            .collect::<Vec<_>>(),
    )?;
    Ok(())
}

fn manifest_signing_bytes(manifest: &Manifest) -> Result<Vec<u8>> {
    let mut bytes = MANIFEST_DOMAIN.to_vec();
    bytes.extend(
        serde_json::to_vec(manifest).map_err(|_| Error::Invalid("manifest cannot be encoded"))?,
    );
    Ok(bytes)
}

fn validate_id(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Error::Invalid(
            "identifier must contain 1-64 ASCII letters, digits, dashes or underscores",
        ));
    }
    Ok(())
}

fn validate_context(context: &RawContext) -> Result<()> {
    validate_id(&context.tenant_id)?;
    validate_id(&context.device_id)?;
    if context.key_epoch == 0 || context.key_epoch > MAX_SAFE_INTEGER {
        return Err(Error::Invalid(
            "raw context epoch must be a positive safe integer",
        ));
    }
    if context.raw_ref.len() != 32
        || !context
            .raw_ref
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::Invalid(
            "raw reference must be 32 lowercase hexadecimal characters",
        ));
    }
    for value in [&context.session_id, &context.harness, &context.event] {
        if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
            return Err(Error::Invalid("invalid event context"));
        }
    }
    Ok(())
}

fn validate_payload(payload: &RawPayload) -> Result<()> {
    if payload.version != VERSION {
        return Err(Error::Invalid("unsupported raw payload version"));
    }
    validate_context(&payload.context)?;
    if payload.fields.is_empty() || payload.fields.len() > 64 || payload.bindings.len() > 64 {
        return Err(Error::Invalid("invalid raw field count"));
    }
    for field in payload.fields.keys() {
        if field.is_empty()
            || field.len() > 128
            || !field
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(Error::Invalid("invalid raw field name"));
        }
    }
    // Some captured fields belong only to the encrypted debug event, so bindings
    // may be a subset. A binding can never name a field absent from that event.
    for (field, spans) in &payload.bindings {
        if !payload.fields.contains_key(field) || spans.is_empty() || spans.len() > 256 {
            return Err(Error::Invalid("invalid raw field binding"));
        }
        let mut seen = HashSet::new();
        for span in spans {
            validate_id(span)?;
            if !seen.insert(span) {
                return Err(Error::Invalid("duplicate raw span binding"));
            }
        }
    }
    Ok(())
}

fn decode_ciphertext(ciphertext_b64: &str) -> Result<Vec<u8>> {
    if ciphertext_b64.len() > MAX_CIPHERTEXT_BYTES.div_ceil(3) * 4 {
        return Err(Error::Oversized("ciphertext"));
    }
    let bytes = STANDARD
        .decode(ciphertext_b64)
        .map_err(|_| Error::Invalid("invalid ciphertext base64"))?;
    if bytes.len() > MAX_CIPHERTEXT_BYTES
        || bytes.len() < 64
        || !bytes.starts_with(b"age-encryption.org/v1\n")
    {
        return Err(Error::Invalid("invalid bounded age ciphertext"));
    }
    Ok(bytes)
}

/// Validate that `bytes` is a bounded binary age ciphertext sealed to native
/// public recipients (not scrypt), without triggering quadratic header rescans.
pub fn validate_sealed_blob_ciphertext(bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_SEALED_BLOB_CIPHERTEXT_BYTES {
        return Err(Error::Oversized("sealed blob ciphertext"));
    }
    if bytes.len() < 64 {
        return Err(Error::Invalid("invalid bounded age ciphertext"));
    }
    decryptor(bytes)?;
    Ok(())
}

fn now_unix_secs() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(|_| Error::Invalid("system clock precedes Unix epoch"))
}

#[cfg(test)]
mod tests;
