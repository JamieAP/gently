//! Owner-authorized workspace policy issuance and encrypted reader recovery.
use super::*;
use std::io::Write;

/// This value contains private material and deliberately has no Debug or
/// Serialize implementation. Only a protected control stream receives it.
pub struct WorkspaceEnrollment {
    pub manifest: SignedManifest,
    pub trust: TrustPin,
    pub encrypted_identity: String,
    identity_b64: Zeroizing<String>,
}
impl WorkspaceEnrollment {
    pub fn encode_private_handoff(&self) -> Result<Zeroizing<Vec<u8>>> {
        let manifest_json = serde_json::to_vec(&self.manifest)
            .map_err(|_| Error::Invalid("cannot encode enrollment"))?;
        let trust_json = serde_json::to_vec(&self.trust)
            .map_err(|_| Error::Invalid("cannot encode enrollment"))?;
        let encrypted_b64 = STANDARD.encode(self.encrypted_identity.as_bytes());
        let cap = manifest_json
            .len()
            .saturating_add(trust_json.len())
            .saturating_add(encrypted_b64.len())
            .saturating_add(self.identity_b64.len())
            .saturating_add(128);
        let mut bytes = Zeroizing::new(Vec::with_capacity(cap));
        bytes.write_all(b"{\"manifest\":")?;
        bytes.write_all(&manifest_json)?;
        bytes.write_all(b",\"trust\":")?;
        bytes.write_all(&trust_json)?;
        writeln!(
            bytes,
            ",\"encrypted_identity_b64\":\"{}\",\"identity_b64\":\"{}\"}}",
            encrypted_b64,
            self.identity_b64.as_str(),
        )?;
        Ok(bytes)
    }
}

pub fn issue_workspace(
    owner: &OwnerKey,
    owner_recipients: &[String],
    tenant: &str,
    expires_unix_secs: u64,
) -> Result<WorkspaceEnrollment> {
    let identity = generate_device_identity();
    let recipient = identity.to_public().to_string();
    let plaintext = identity.to_string();
    let encrypted = encrypt_bytes(owner_recipients, plaintext.expose_secret().as_bytes())?;
    let manifest = Manifest {
        version: VERSION,
        tenant_id: tenant.to_owned(),
        key_epoch: 1,
        expires_unix_secs,
        readers: vec![Recipient {
            device_id: "workspace-reader".into(),
            key_id: new_raw_ref(),
            recipient,
        }],
    };
    finish(
        owner,
        manifest,
        encrypted,
        plaintext.expose_secret().as_bytes(),
    )
}

pub fn resume_workspace(
    owner: &OwnerKey,
    identities: &ReaderIdentities,
    previous: &SignedManifest,
    trust: &TrustPin,
    encrypted: &str,
    expires_unix_secs: u64,
) -> Result<WorkspaceEnrollment> {
    if trust.owner_verify_key_b64 != owner.verification_key_b64() {
        return Err(Error::Invalid("workspace belongs to a different owner"));
    }
    VerifiedManifest::verify_at(previous, trust, 0)?;
    let plaintext = decrypt_bytes(encrypted, identities, 64 * 1024)?;
    let text =
        std::str::from_utf8(&plaintext).map_err(|_| Error::Invalid("invalid reader identity"))?;
    let identity: DeviceIdentity = text
        .trim()
        .parse()
        .map_err(|_| Error::Invalid("invalid reader identity"))?;
    let recipient = identity.to_public().to_string();
    if !previous
        .manifest
        .readers
        .iter()
        .any(|reader| reader.recipient == recipient)
    {
        return Err(Error::Invalid("reader does not match retained policy"));
    }
    let mut manifest = previous.manifest.clone();
    manifest.key_epoch = manifest
        .key_epoch
        .checked_add(1)
        .filter(|epoch| *epoch <= MAX_SAFE_INTEGER)
        .ok_or(Error::Invalid("workspace reader epoch is exhausted"))?;
    manifest.expires_unix_secs = expires_unix_secs;
    finish(owner, manifest, encrypted.to_owned(), &plaintext)
}

fn finish(
    owner: &OwnerKey,
    manifest: Manifest,
    encrypted_identity: String,
    identity: &[u8],
) -> Result<WorkspaceEnrollment> {
    let manifest = sign_manifest(manifest, owner)?;
    let trust = TrustPin {
        tenant_id: manifest.manifest.tenant_id.clone(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: manifest.manifest.key_epoch,
        manifest_digest: manifest_digest(&manifest.manifest)?,
    };
    VerifiedManifest::verify(&manifest, &trust)?;
    Ok(WorkspaceEnrollment {
        manifest,
        trust,
        encrypted_identity,
        identity_b64: Zeroizing::new(STANDARD.encode(identity)),
    })
}

pub fn decode_encrypted_identity(encoded: &str) -> Result<String> {
    if encoded.len() > (64 * 1024usize).div_ceil(3) * 4 {
        return Err(Error::Oversized("encrypted reader"));
    }
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| Error::Invalid("invalid encrypted reader encoding"))?;
    if bytes.len() > 64 * 1024 {
        return Err(Error::Oversized("encrypted reader"));
    }
    String::from_utf8(bytes).map_err(|_| Error::Invalid("invalid encrypted reader encoding"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn issued_readers_can_be_recovered_only_by_the_enrolled_owner() {
        let owner = OwnerKey::generate();
        let reader = generate_device_identity();
        let identities = ReaderIdentities::from_native(vec![reader.clone()]);
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let first = issue_workspace(
            &owner,
            &[reader.to_public().to_string()],
            "clean-workspace",
            expires,
        )
        .unwrap();
        let resumed = resume_workspace(
            &owner,
            &identities,
            &first.manifest,
            &first.trust,
            &first.encrypted_identity,
            expires + 3600,
        )
        .unwrap();
        assert_eq!(
            first.manifest.manifest.readers,
            resumed.manifest.manifest.readers
        );
        assert_eq!(
            resumed.manifest.manifest.key_epoch,
            first.manifest.manifest.key_epoch + 1
        );
        let handoff = resumed.encode_private_handoff().unwrap();
        let decoded: serde_json::Value = serde_json::from_slice(&handoff).unwrap();
        assert!(decoded["identity_b64"].as_str().is_some());
        let other = OwnerKey::generate();
        assert!(resume_workspace(
            &other,
            &identities,
            &first.manifest,
            &first.trust,
            &first.encrypted_identity,
            expires
        )
        .is_err());
    }
}
