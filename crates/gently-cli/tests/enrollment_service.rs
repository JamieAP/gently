#![cfg(unix)]

use age::secrecy::ExposeSecret;
use base64::{engine::general_purpose::STANDARD, Engine};
use gently_raw::{
    DeviceIdentity, OwnerKey, ReaderIdentities, SignedManifest, TrustPin, VerifiedManifest,
};
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{fs::FileTypeExt, net::UnixStream, process::CommandExt},
    os::{fd::FromRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

fn write_private(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

struct ServiceGuard(Child);

impl std::ops::Deref for ServiceGuard {
    type Target = Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ServiceGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_service(
    socket: &Path,
    owner_key: &Path,
    reader_text: &[u8],
    owner_reader_recipient: &str,
) -> ServiceGuard {
    // Serialize pipe creation + FD_CLOEXEC + spawn across parallel test threads
    // so a sibling test's long-lived daemon child never inherits this pipe's
    // write end and blocks EOF on `--identity-fd`.
    static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let mut descriptors = [-1; 2];
    assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
    let (read_fd, write_fd) = (descriptors[0], descriptors[1]);
    unsafe {
        assert_eq!(libc::fcntl(read_fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        assert_eq!(libc::fcntl(write_fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
    }
    let child_fd = 198;
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("gently"));
    command
        .args([
            "raw",
            "enrollment",
            "serve",
            "--socket",
            socket.to_str().unwrap(),
            "--owner-key",
            owner_key.to_str().unwrap(),
            "--identity-fd",
            "198",
            "--recipient",
            owner_reader_recipient,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(move || {
            libc::close(write_fd);
            if libc::dup2(read_fd, child_fd) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if read_fd != child_fd {
                libc::close(read_fd);
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    unsafe {
        libc::close(read_fd);
    }
    let mut writer = unsafe { File::from_raw_fd(write_fd) };
    writer.write_all(reader_text).unwrap();
    writer.write_all(b"\n").unwrap();
    drop(writer);
    drop(_guard);
    ServiceGuard(child)
}

fn wait_for_socket(child: &mut Child, socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(metadata) = fs::symlink_metadata(socket) {
            assert!(metadata.file_type().is_socket());
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            let mut error = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut error)
                .unwrap();
            panic!("enrollment service exited ({status}): {error}");
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            let mut error = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut error)
                .unwrap();
            panic!("enrollment service did not bind: {error}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn request(socket: &Path, tenant: &str, retained: Option<&Value>) -> Value {
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("gently"));
    command
        .args([
            "raw",
            "enrollment",
            "request",
            "--socket",
            socket.to_str().unwrap(),
            "--tenant",
            tenant,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(retained) = retained {
        serde_json::to_writer(child.stdin.as_mut().unwrap(), retained).unwrap();
    }
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "request failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn verify_handoff(
    value: &Value,
    tenant: &str,
    owner_public: &str,
    owner_reader: &DeviceIdentity,
) -> (SignedManifest, TrustPin) {
    let signed: SignedManifest = serde_json::from_value(value["manifest"].clone()).unwrap();
    let trust: TrustPin = serde_json::from_value(value["trust"].clone()).unwrap();
    assert_eq!(signed.manifest.tenant_id, tenant);
    assert_eq!(trust.tenant_id, tenant);
    assert_eq!(trust.owner_verify_key_b64, owner_public);
    VerifiedManifest::verify(&signed, &trust).unwrap();

    let identity_bytes = STANDARD
        .decode(value["identity_b64"].as_str().unwrap())
        .unwrap();
    let encrypted = gently_raw::enrollment::decode_encrypted_identity(
        value["encrypted_identity_b64"].as_str().unwrap(),
    )
    .unwrap();
    let reader: DeviceIdentity = std::str::from_utf8(&identity_bytes)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        signed.manifest.readers[0].recipient,
        reader.to_public().to_string()
    );
    let decrypted = gently_raw::decrypt_bytes(
        &encrypted,
        &ReaderIdentities::from_native(vec![owner_reader.clone()]),
        64 * 1024,
    )
    .unwrap();
    assert_eq!(&*decrypted, identity_bytes.as_slice());
    (signed, trust)
}

#[test]
fn owner_enrollment_uses_inherited_identity_and_resumes_the_same_reader() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let owner_reader = gently_raw::generate_device_identity();
    let owner_reader_text = owner_reader.to_string();
    let owner_reader_text = ExposeSecret::expose_secret(&owner_reader_text).as_bytes();
    let owner = OwnerKey::generate();
    let encrypted_owner = gently_raw::encrypt_bytes(
        &[owner_reader.to_public().to_string()],
        &owner.secret_bytes(),
    )
    .unwrap();
    let owner_key_path = root.join("owner.age");
    write_private(&owner_key_path, encrypted_owner.as_bytes());

    let first_socket = root.join("enrollment-first.sock");
    let mut first_service = spawn_service(
        &first_socket,
        &owner_key_path,
        owner_reader_text,
        &owner_reader.to_public().to_string(),
    );
    wait_for_socket(&mut first_service, &first_socket);
    let first = request(&first_socket, "workspace-fixture", None);
    let (first_signed, _) = verify_handoff(
        &first,
        "workspace-fixture",
        &owner.verification_key_b64(),
        &owner_reader,
    );
    let identity_bytes = STANDARD
        .decode(first["identity_b64"].as_str().unwrap())
        .unwrap();
    let encrypted_identity = gently_raw::enrollment::decode_encrypted_identity(
        first["encrypted_identity_b64"].as_str().unwrap(),
    )
    .unwrap();
    let decrypted = gently_raw::decrypt_bytes(
        &encrypted_identity,
        &ReaderIdentities::from_native(vec![owner_reader.clone()]),
        64 * 1024,
    )
    .unwrap();
    assert_eq!(&*decrypted, identity_bytes.as_slice());
    stop(&mut first_service);

    let second_socket = root.join("enrollment-resume.sock");
    let mut second_service = spawn_service(
        &second_socket,
        &owner_key_path,
        owner_reader_text,
        &owner_reader.to_public().to_string(),
    );
    wait_for_socket(&mut second_service, &second_socket);
    let retained = json!({
        "manifest": first["manifest"],
        "trust": first["trust"],
        "encrypted_identity_b64": first["encrypted_identity_b64"],
    });
    let resumed = request(&second_socket, "workspace-fixture", Some(&retained));
    let (resumed_signed, _) = verify_handoff(
        &resumed,
        "workspace-fixture",
        &owner.verification_key_b64(),
        &owner_reader,
    );
    assert_eq!(
        first_signed.manifest.readers,
        resumed_signed.manifest.readers
    );
    assert!(resumed_signed.manifest.key_epoch > first_signed.manifest.key_epoch);

    // Repeating the EXACT same retained resume request must hit the cache on second attempt.
    let repeated_resume = request(&second_socket, "workspace-fixture", Some(&retained));
    let (repeated_signed, _) = verify_handoff(
        &repeated_resume,
        "workspace-fixture",
        &owner.verification_key_b64(),
        &owner_reader,
    );
    assert_eq!(
        repeated_signed.manifest.key_epoch,
        resumed_signed.manifest.key_epoch
    );

    // Resuming with the newer epoch-2 manifest advances max_epochs to 3 and replaces the cache key;
    // re-presenting the older epoch-1 manifest must then fail rollback protection.
    let newer_retained = json!({
        "manifest": resumed["manifest"],
        "trust": resumed["trust"],
        "encrypted_identity_b64": resumed["encrypted_identity_b64"],
    });
    let advanced = request(&second_socket, "workspace-fixture", Some(&newer_retained));
    let (advanced_signed, _) = verify_handoff(
        &advanced,
        "workspace-fixture",
        &owner.verification_key_b64(),
        &owner_reader,
    );
    assert!(advanced_signed.manifest.key_epoch > resumed_signed.manifest.key_epoch);

    let mut rb_cmd = Command::new(assert_cmd::cargo::cargo_bin!("gently"));
    rb_cmd
        .args([
            "raw",
            "enrollment",
            "request",
            "--socket",
            second_socket.to_str().unwrap(),
            "--tenant",
            "workspace-fixture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut rb_child = rb_cmd.spawn().unwrap();
    serde_json::to_writer(rb_child.stdin.as_mut().unwrap(), &retained).unwrap();
    drop(rb_child.stdin.take());
    assert!(!rb_child.wait_with_output().unwrap().status.success());

    // Repeat request with DIFFERENT retained state on the same live service must
    // not blindly return the earlier cached enrollment entry.
    let mismatch = json!({
        "manifest": first["manifest"],
        "trust": {
            "tenant_id": first["trust"]["tenant_id"],
            "owner_verify_key_b64": first["trust"]["owner_verify_key_b64"],
            "min_epoch": first["trust"]["min_epoch"],
            "manifest_digest": "0000000000000000000000000000000000000000000000000000000000000000",
        },
        "encrypted_identity_b64": first["encrypted_identity_b64"],
    });
    let mut reject_cmd = Command::new(assert_cmd::cargo::cargo_bin!("gently"));
    reject_cmd
        .args([
            "raw",
            "enrollment",
            "request",
            "--socket",
            second_socket.to_str().unwrap(),
            "--tenant",
            "workspace-fixture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut reject_child = reject_cmd.spawn().unwrap();
    serde_json::to_writer(reject_child.stdin.as_mut().unwrap(), &mismatch).unwrap();
    drop(reject_child.stdin.take());
    let reject_out = reject_child.wait_with_output().unwrap();
    assert!(!reject_out.status.success());

    // Tampered signature_b64 / owner_verify_key_b64 / min_epoch with identical manifest_digest
    // must also be rejected even on the live service cache.
    let mut bad_sig = retained.clone();
    bad_sig["manifest"]["signature_b64"] = json!(
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="
    );
    let mut bad_owner = retained.clone();
    bad_owner["trust"]["owner_verify_key_b64"] =
        json!("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
    let mut bad_epoch = retained.clone();
    bad_epoch["trust"]["min_epoch"] = json!(99);
    for forged in [bad_sig, bad_owner, bad_epoch] {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("gently"));
        cmd.args([
            "raw",
            "enrollment",
            "request",
            "--socket",
            second_socket.to_str().unwrap(),
            "--tenant",
            "workspace-fixture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        serde_json::to_writer(child.stdin.as_mut().unwrap(), &forged).unwrap();
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success(), "forged retained policy must fail");
    }

    stop(&mut second_service);
}

#[test]
fn malformed_oversized_request_is_bounded_and_service_stays_available() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let owner_reader = gently_raw::generate_device_identity();
    let owner_reader_text = owner_reader.to_string();
    let owner_reader_text = ExposeSecret::expose_secret(&owner_reader_text).as_bytes();
    let owner = OwnerKey::generate();
    let encrypted_owner = gently_raw::encrypt_bytes(
        &[owner_reader.to_public().to_string()],
        &owner.secret_bytes(),
    )
    .unwrap();
    let owner_key_path = root.join("owner.age");
    write_private(&owner_key_path, encrypted_owner.as_bytes());
    let socket = root.join("enrollment.sock");
    let mut service = spawn_service(
        &socket,
        &owner_key_path,
        owner_reader_text,
        &owner_reader.to_public().to_string(),
    );
    wait_for_socket(&mut service, &socket);

    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(&vec![b'x'; 256 * 1024 + 1]).unwrap();
    let mut response = Vec::new();
    BufReader::new(stream)
        .read_until(b'\n', &mut response)
        .unwrap();
    assert_eq!(response, b"{\"error\":\"Enrollment rejected\"}\n");
    assert!(service.try_wait().unwrap().is_none());

    let accepted = request(&socket, "workspace-after-malformed", None);
    verify_handoff(
        &accepted,
        "workspace-after-malformed",
        &owner.verification_key_b64(),
        &owner_reader,
    );
    stop(&mut service);
}

#[test]
fn request_refuses_to_write_private_handoff_to_a_terminal() {
    let mut master = -1;
    let mut slave = -1;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let stdout = unsafe { File::from_raw_fd(slave) };
    let output = Command::new(assert_cmd::cargo::cargo_bin!("gently"))
        .args([
            "raw",
            "enrollment",
            "request",
            "--socket",
            "/missing/enrollment.sock",
            "--tenant",
            "workspace-fixture",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    unsafe {
        libc::close(master);
    }
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("private enrollment handoff requires stdout to be piped"));
}
