//! A run-scoped owner enrollment service. Private output belongs only on pipes.
use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use gently_raw::{
    enrollment::{self, WorkspaceEnrollment},
    OwnerKey, ReaderIdentities, SignedManifest, TrustPin, VerifiedManifest,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

const MAX_FRAME: u64 = 256 * 1024;
const MAX_CACHED_ENROLLMENTS: usize = 1024;

#[derive(Subcommand)]
pub enum Command {
    /// Unlock the enrollment authority once and serve protected workspace requests.
    Serve {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        owner_key: PathBuf,
        #[arg(
            long,
            conflicts_with = "identity_fd",
            required_unless_present = "identity_fd"
        )]
        identity: Option<PathBuf>,
        #[arg(long, conflicts_with = "identity")]
        identity_fd: Option<i32>,
        #[arg(long, required = true)]
        recipient: Vec<String>,
    },
    /// Request a private handoff; pipe stdout directly into workspace enrollment.
    Request {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        tenant: String,
    },
}

pub fn run(command: Command) -> Result<()> {
    let _ = crate::disable_core_dumps();
    match command {
        Command::Serve {
            socket,
            owner_key,
            identity,
            identity_fd,
            recipient,
        } => {
            let identities = if let Some(fd) = identity_fd {
                let file = crate::cmd_export::claim_identity_fd(fd)?;
                gently_raw::load_identities_from_reader(file)?
            } else {
                let path = identity.context("identity is required")?;
                gently_store::private_fs::harden_existing_file(&path)?;
                gently_raw::load_identities(&path)?
            };
            let encrypted = read_file(&owner_key, 64 * 1024, true)?;
            let plaintext = gently_raw::decrypt_bytes(
                std::str::from_utf8(&encrypted)?.trim(),
                &identities,
                32,
            )?;
            let owner = OwnerKey::from_secret_bytes(&plaintext)?;
            serve(&socket, &owner, &identities, &recipient)
        }
        Command::Request { socket, tenant } => request(&socket, &tenant),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retained {
    manifest: SignedManifest,
    trust: TrustPin,
    encrypted_identity_b64: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    tenant_id: String,
    #[serde(default)]
    retained: Option<Retained>,
}

fn read_file(path: &Path, maximum: u64, private_secret: bool) -> Result<Vec<u8>> {
    let file = if private_secret {
        gently_store::private_fs::harden_existing_file(path)?;
        crate::local_raw::open_regular_owned_file(path)?
    } else {
        crate::local_raw::open_regular_owned_file(path)?
    };
    let mut bytes = Vec::new();
    file.take(maximum + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= maximum,
        "enrollment file exceeds limit"
    );
    Ok(bytes)
}
fn read_frame(mut reader: impl Read) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_FRAME as usize));
    let mut chunk = Zeroizing::new([0u8; 4096]);
    loop {
        let n = reader.read(&mut chunk[..])?;
        if n == 0 {
            anyhow::bail!("invalid enrollment frame");
        }
        let slice = &chunk[..n];
        if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
            ensure!(
                (bytes.len() + pos + 1) as u64 <= MAX_FRAME,
                "invalid enrollment frame"
            );
            bytes.extend_from_slice(&slice[..=pos]);
            return Ok(bytes);
        }
        ensure!(
            (bytes.len() + n) as u64 <= MAX_FRAME,
            "invalid enrollment frame"
        );
        bytes.extend_from_slice(slice);
    }
}

fn check_peer(stream: &UnixStream) -> Result<()> {
    #[cfg(target_os = "linux")]
    let uid = {
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        ensure!(
            unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    &mut credentials as *mut _ as *mut _,
                    &mut size,
                )
            } == 0,
            "cannot verify enrollment peer"
        );
        credentials.uid
    };
    #[cfg(target_os = "macos")]
    let uid = {
        let (mut uid, mut gid) = (0, 0);
        ensure!(
            unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0,
            "cannot verify enrollment peer"
        );
        uid
    };
    ensure!(
        uid == unsafe { libc::geteuid() },
        "enrollment peer differs from owner"
    );
    Ok(())
}

fn serve(
    path: &Path,
    owner: &OwnerKey,
    identities: &ReaderIdentities,
    recipients: &[String],
) -> Result<()> {
    use sha2::{Digest, Sha256};

    struct CachedEnrollment {
        enrollment: WorkspaceEnrollment,
        expires_unix_secs: u64,
        retained_digest: Option<[u8; 32]>,
    }

    ensure!(path.is_absolute(), "enrollment socket must be absolute");
    let directory = path.parent().context("socket parent")?;
    gently_store::private_fs::ensure_private_dir(directory)?;
    ensure!(
        fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "enrollment socket already exists"
    );
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    struct SocketGuard {
        path: std::path::PathBuf,
        inode: u64,
    }
    impl Drop for SocketGuard {
        fn drop(&mut self) {
            if let Ok(meta) = fs::symlink_metadata(&self.path) {
                if meta.ino() == self.inode {
                    let _ = fs::remove_file(&self.path);
                }
            }
        }
    }
    let _socket_guard = SocketGuard {
        path: path.to_path_buf(),
        inode: fs::symlink_metadata(path)?.ino(),
    };
    let mut issued: BTreeMap<String, CachedEnrollment> = BTreeMap::new();
    let mut max_epochs: BTreeMap<String, u64> = BTreeMap::new();
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(err) => {
                let transient =
                    matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::ConnectionAborted
                    ) || matches!(err.raw_os_error(), Some(libc::EMFILE | libc::ENFILE));
                if transient {
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }
                return Err(err.into());
            }
        };
        let outcome = (|| -> Result<()> {
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            check_peer(&stream)?;
            let frame = read_frame(&stream)?;
            let request: Request = serde_json::from_slice(&frame)?;
            ensure!(
                !request.tenant_id.is_empty()
                    && request.tenant_id.len() <= 64
                    && request
                        .tenant_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
                "invalid tenant"
            );
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            issued.retain(|_, cached| now.saturating_add(60) < cached.expires_unix_secs);
            let retained_digest = if let Some(ref retained) = request.retained {
                ensure!(
                    retained.manifest.manifest.tenant_id == request.tenant_id
                        && retained.trust.tenant_id == request.tenant_id,
                    "retained tenant differs"
                );
                ensure!(
                    retained.trust.owner_verify_key_b64 == owner.verification_key_b64(),
                    "retained owner key differs"
                );
                VerifiedManifest::verify_at(&retained.manifest, &retained.trust, 0)?;
                let canonical = serde_json::to_vec(retained)?;
                let digest: [u8; 32] = Sha256::digest(&canonical).into();
                Some(digest)
            } else {
                None
            };
            if let Some(existing) = issued.get(&request.tenant_id) {
                ensure!(
                    existing.retained_digest.is_some() == retained_digest.is_some(),
                    "cannot switch enrollment mode for active tenant"
                );
            }
            let cache_valid = issued
                .get(&request.tenant_id)
                .is_some_and(|cached| cached.retained_digest == retained_digest);
            if !cache_valid {
                check_enrollment_issue_policy(
                    &request.tenant_id,
                    request
                        .retained
                        .as_ref()
                        .map(|r| r.manifest.manifest.key_epoch),
                    &issued_keys_contains(&issued, &request.tenant_id),
                    issued.len(),
                    &max_epochs,
                )?;
                let expiry = now + 86400;
                let value = if let Some(retained) = request.retained {
                    enrollment::resume_workspace(
                        owner,
                        identities,
                        &retained.manifest,
                        &retained.trust,
                        &enrollment::decode_encrypted_identity(&retained.encrypted_identity_b64)?,
                        expiry,
                    )?
                } else {
                    enrollment::issue_workspace(owner, recipients, &request.tenant_id, expiry)?
                };
                let next_epoch = value.manifest.manifest.key_epoch;
                max_epochs
                    .entry(request.tenant_id.clone())
                    .and_modify(|e| *e = (*e).max(next_epoch))
                    .or_insert(next_epoch);
                issued.insert(
                    request.tenant_id.clone(),
                    CachedEnrollment {
                        enrollment: value,
                        expires_unix_secs: expiry,
                        retained_digest,
                    },
                );
            }
            let cached = issued
                .get(&request.tenant_id)
                .context("missing enrollment")?;
            stream.write_all(&cached.enrollment.encode_private_handoff()?)?;
            Ok(())
        })();
        if outcome.is_err() {
            let _ = stream.write_all(b"{\"error\":\"Enrollment rejected\"}\n");
        }
    }
}

fn request(path: &Path, tenant: &str) -> Result<()> {
    use std::io::IsTerminal;
    ensure!(
        !std::io::stdout().is_terminal(),
        "private enrollment handoff requires stdout to be piped"
    );
    let metadata = fs::symlink_metadata(path)?;
    let parent = fs::symlink_metadata(path.parent().context("socket parent")?)?;
    ensure!(
        metadata.file_type().is_socket()
            && metadata.mode() & 0o777 == 0o600
            && metadata.uid() == unsafe { libc::geteuid() }
            && parent.is_dir()
            && parent.mode() & 0o777 == 0o700
            && parent.uid() == metadata.uid(),
        "unsafe enrollment socket"
    );
    let mut stream = UnixStream::connect(path)?;
    check_peer(&stream)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    // Optional stdin contains only retained public policy and encrypted identity.
    let retained: Option<serde_json::Value> = if std::io::stdin().is_terminal() {
        None
    } else {
        let mut bytes = Vec::new();
        std::io::stdin()
            .take(MAX_FRAME + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_FRAME,
            "retained enrollment exceeds limit"
        );
        if bytes.is_empty() {
            None
        } else {
            Some(serde_json::from_slice(&bytes)?)
        }
    };
    serde_json::to_writer(
        &mut stream,
        &serde_json::json!({"tenant_id":tenant,"retained":retained}),
    )?;
    stream.write_all(b"\n")?;
    let response = read_frame(&stream)?;
    ensure!(
        !response.starts_with(b"{\"error\""),
        "enrollment request rejected"
    );
    std::io::stdout().write_all(&response)?;
    Ok(())
}

fn issued_keys_contains<T>(issued: &BTreeMap<String, T>, tenant_id: &str) -> bool {
    issued.contains_key(tenant_id)
}

fn check_enrollment_issue_policy(
    tenant_id: &str,
    retained_epoch: Option<u64>,
    issued_hit: &bool,
    issued_len: usize,
    max_epochs: &BTreeMap<String, u64>,
) -> Result<()> {
    match (retained_epoch, max_epochs.get(tenant_id)) {
        (Some(epoch), Some(&min_epoch)) => {
            ensure!(
                epoch >= min_epoch,
                "retained manifest rolls back enrolled epoch"
            );
        }
        (None, Some(_)) => {
            anyhow::bail!("previously enrolled tenant requires retained manifest");
        }
        _ => {}
    }
    ensure!(
        *issued_hit || issued_len < MAX_CACHED_ENROLLMENTS,
        "enrollment cache capacity reached"
    );
    ensure!(
        max_epochs.contains_key(tenant_id) || max_epochs.len() < MAX_CACHED_ENROLLMENTS,
        "enrollment epoch tracking capacity reached"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrollment_policy_blocks_fresh_reset_and_full_epoch_tracking() {
        let mut epochs = BTreeMap::new();
        epochs.insert("tenant-a".to_string(), 4);

        // Once enrolled, retained: None cannot reset epoch 4 back to epoch 1 even after cache expiry.
        assert!(check_enrollment_issue_policy("tenant-a", None, &false, 0, &epochs).is_err());
        // Lower retained epoch is rejected.
        assert!(check_enrollment_issue_policy("tenant-a", Some(3), &false, 0, &epochs).is_err());
        // Same or higher epoch passes even when cache is empty.
        assert!(check_enrollment_issue_policy("tenant-a", Some(4), &false, 0, &epochs).is_ok());

        // When max_epochs is full, new tenants fail closed rather than dropping rollback tracking.
        for i in 1..MAX_CACHED_ENROLLMENTS {
            epochs.insert(format!("t-{i}"), 1);
        }
        assert!(check_enrollment_issue_policy("new-tenant", None, &false, 0, &epochs).is_err());
    }

    #[test]
    fn read_frame_preallocates_without_reallocating() {
        let mut data = vec![b'a'; 16_384];
        data.push(b'\n');
        let frame = read_frame(std::io::Cursor::new(data)).unwrap();
        assert_eq!(frame.capacity(), MAX_FRAME as usize);
        assert_eq!(frame.len(), 16_385);
    }
}
