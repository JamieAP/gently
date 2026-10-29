//! A run-scoped owner enrollment service. Private output belongs only on pipes.
use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use gently_raw::{
    enrollment::{self, WorkspaceEnrollment},
    OwnerKey, ReaderIdentities, SignedManifest, TrustPin,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAX_FRAME: u64 = 256 * 1024;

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
    match command {
        Command::Serve {
            socket,
            owner_key,
            identity,
            identity_fd,
            recipient,
        } => {
            let identities = if let Some(fd) = identity_fd {
                ensure!(fd >= 3, "identity descriptor must be private");
                gently_raw::load_identities_from_reader(unsafe { File::from_raw_fd(fd) })?
            } else {
                let path = identity.context("identity is required")?;
                gently_store::private_fs::harden_existing_file(&path)?;
                gently_raw::load_identities(&path)?
            };
            gently_store::private_fs::harden_existing_file(&owner_key)?;
            let encrypted = read_file(&owner_key, 64 * 1024)?;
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

#[derive(Deserialize)]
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

fn read_file(path: &Path, maximum: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(maximum + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= maximum,
        "enrollment file exceeds limit"
    );
    Ok(bytes)
}
fn read_frame(reader: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    BufReader::new(reader.take(MAX_FRAME + 1)).read_until(b'\n', &mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_FRAME && bytes.last() == Some(&b'\n'),
        "invalid enrollment frame"
    );
    Ok(bytes)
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
    ensure!(path.is_absolute(), "enrollment socket must be absolute");
    let directory = path.parent().context("socket parent")?;
    gently_store::private_fs::ensure_private_dir(directory)?;
    ensure!(!path.exists(), "enrollment socket already exists");
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    let mut issued: BTreeMap<String, WorkspaceEnrollment> = BTreeMap::new();
    for connection in listener.incoming() {
        let mut stream = connection?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let outcome = (|| -> Result<()> {
            check_peer(&stream)?;
            let request: Request = serde_json::from_slice(&read_frame(&stream)?)?;
            ensure!(
                !request.tenant_id.is_empty()
                    && request.tenant_id.len() <= 64
                    && request
                        .tenant_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
                "invalid tenant"
            );
            if !issued.contains_key(&request.tenant_id) {
                let expiry = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 86400;
                let value = if let Some(retained) = request.retained {
                    ensure!(
                        retained.manifest.manifest.tenant_id == request.tenant_id,
                        "retained tenant differs"
                    );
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
                issued.insert(request.tenant_id.clone(), value);
            }
            let value = issued
                .get(&request.tenant_id)
                .context("missing enrollment")?;
            stream.write_all(&value.encode_private_handoff()?)?;
            Ok(())
        })();
        if outcome.is_err() {
            let _ = stream.write_all(b"{\"error\":\"Enrollment rejected\"}\n");
        }
    }
    Ok(())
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
    let response = zeroize::Zeroizing::new(read_frame(&stream)?);
    ensure!(
        !response.starts_with(b"{\"error\""),
        "enrollment request rejected"
    );
    std::io::stdout().write_all(&response)?;
    Ok(())
}
