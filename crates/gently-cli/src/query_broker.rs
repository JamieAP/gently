//! Read-only delegation to the already-unlocked watcher. The token stays in
//! its memory; no TCP listener, secret handoff, vault calls or native auth reads.

use crate::config::Config;
use crate::query_client::QueryFailure;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

/// A watcher rejected a query parameter. Watchers started before paged trace
/// queries reject `page`, so the trace reader falls back to the legacy query.
#[derive(Debug)]
pub struct UnsupportedQueryParameter;
impl std::fmt::Display for UnsupportedQueryParameter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unsupported query parameter")
    }
}
impl std::error::Error for UnsupportedQueryParameter {}

const MAX_REQUEST: u64 = 512 * 1024;
const MAX_RESPONSE: u64 = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    collector_url: String,
    tenant_id: String,
    params: Vec<(String, String)>,
}

/// Validate without following a symlink. A socket and its directory must be
/// private and owned by the same user. Same-user processes share query access.
pub fn validate_socket(path: &Path) -> Result<()> {
    anyhow::ensure!(path.is_absolute(), "query socket path must be absolute");
    let metadata = std::fs::symlink_metadata(path)?;
    let parent = std::fs::symlink_metadata(path.parent().context("socket has no parent")?)?;
    anyhow::ensure!(
        metadata.file_type().is_socket()
            && metadata.mode() & 0o777 == 0o600
            && metadata.uid() == unsafe { libc::geteuid() },
        "query socket must be an owner-only Unix socket"
    );
    anyhow::ensure!(
        parent.is_dir() && parent.mode() & 0o777 == 0o700 && metadata.uid() == parent.uid(),
        "query socket directory must be owner-only"
    );
    Ok(())
}

pub struct QueryBroker {
    listener: std::os::unix::net::UnixListener,
    path: PathBuf,
    inode: u64,
}

impl QueryBroker {
    /// Caller serializes stale-socket recovery: the exporter lock for legacy
    /// combined watchers, or the query lock for the standalone service broker.
    pub fn bind(cfg: &Config) -> Result<Self> {
        cfg.require_reader()?;
        cfg.ensure_state_dir()?;
        let path = cfg.runtime_dir().join("query.sock");
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.file_type().is_socket(),
                    "query socket path is not a socket"
                );
                validate_socket(&path)?;
                match std::os::unix::net::UnixStream::connect(&path) {
                    Ok(_) => anyhow::bail!("query socket is already in use"),
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                        std::fs::remove_file(&path)?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let inode = std::fs::symlink_metadata(&path)?.ino();
        Ok(Self {
            listener,
            path,
            inode,
        })
    }

    pub async fn serve(
        &self,
        cfg: &Config,
        raw_identities: Option<std::sync::Arc<gently_raw::ReaderIdentities>>,
    ) -> Result<()> {
        // Ensure a crash while holding decrypted identities can never dump RAM
        // into a core file.
        let _ = crate::disable_core_dumps();
        let listener = UnixListener::from_std(self.listener.try_clone()?)?;
        let timeout = Duration::from_secs(cfg.query_timeout_secs.max(1));
        let client = std::sync::Arc::new(crate::collector::CollectorClient::new(
            &cfg.collector_url,
            cfg.query_token(),
            &cfg.tenant_id,
            cfg.query_timeout_secs.max(1),
        )?);
        let raw_resolve_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
        let mut requests = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = accept_with_retry(|| listener.accept()) => {
                    let (mut stream, _) = accepted;
                    // ACLs can grant access beyond BSD mode bits. Authenticate
                    // each socket peer before delegating the watcher credential.
                    if !stream.peer_cred().is_ok_and(|peer| peer.uid() == unsafe { libc::geteuid() }) { continue; }
                    if requests.len() >= 16 {
                        let _ = tokio::time::timeout(Duration::from_millis(100),
                            stream.write_all(b"{\"error\":\"query broker busy\"}\n")).await;
                        continue;
                    }
                    let client = client.clone();
                    let url = cfg.collector_url.trim_end_matches('/').to_string();
                    let tenant = cfg.tenant_id.clone();
                    let raw_identities = raw_identities.clone();
                    let raw_resolve_sem = raw_resolve_sem.clone();
                    requests.spawn(async move {
                        let _ = respond(
                            stream,
                            &client,
                            &url,
                            &tenant,
                            raw_identities,
                            raw_resolve_sem,
                            timeout,
                        )
                        .await;
                    });
                }
                _ = requests.join_next(), if !requests.is_empty() => {}
            }
        }
    }
}

async fn accept_with_retry<T, F, Fut>(mut accept: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<T>>,
{
    let mut delay = Duration::from_millis(25);
    loop {
        match accept().await {
            Ok(value) => return value,
            Err(_) => {
                // Connection aborts and resource pressure must not stop export.
                // Never log platform error text or any client-provided value.
                tracing::warn!("local query broker accept failed; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
        }
    }
}

impl Drop for QueryBroker {
    fn drop(&mut self) {
        // Leave a replaced path untouched.
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && m.ino() == self.inode)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

async fn read_line(
    mut stream: impl tokio::io::AsyncRead + Unpin,
    cap: u64,
) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    let cap_usize = usize::try_from(cap).unwrap_or(usize::MAX);
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(cap_usize.min(8192)));
    let mut chunk = zeroize::Zeroizing::new([0u8; 8192]);
    loop {
        let max_read = cap_usize
            .saturating_add(1)
            .saturating_sub(bytes.len())
            .min(chunk.len());
        if max_read == 0 {
            anyhow::bail!("invalid query message size or framing");
        }
        let n = stream.read(&mut chunk[..max_read]).await?;
        if n == 0 {
            break;
        }
        let slice = &chunk[..n];
        let take_len = slice
            .iter()
            .position(|&b| b == b'\n')
            .map_or(n, |pos| pos + 1);
        let new_len = bytes.len().saturating_add(take_len);
        if new_len > cap_usize {
            anyhow::bail!("invalid query message size or framing");
        }
        if new_len > bytes.capacity() {
            let next_cap = bytes
                .capacity()
                .saturating_mul(2)
                .max(new_len)
                .min(cap_usize);
            let mut grown = zeroize::Zeroizing::new(Vec::with_capacity(next_cap));
            grown.extend_from_slice(&bytes);
            bytes = grown;
        }
        bytes.extend_from_slice(&slice[..take_len]);
        if bytes.last() == Some(&b'\n') {
            return Ok(bytes);
        }
    }
    anyhow::ensure!(
        !bytes.is_empty() && bytes.len() <= cap_usize && bytes.last() == Some(&b'\n'),
        "invalid query message size or framing"
    );
    Ok(bytes)
}

enum ForwardReply {
    Json(Value),
    PreEncoded(zeroize::Zeroizing<Vec<u8>>),
}

async fn respond(
    mut stream: UnixStream,
    client: &crate::collector::CollectorClient,
    url: &str,
    tenant: &str,
    raw_identities: Option<std::sync::Arc<gently_raw::ReaderIdentities>>,
    raw_resolve_sem: std::sync::Arc<tokio::sync::Semaphore>,
    timeout: Duration,
) -> Result<()> {
    let read_res = tokio::time::timeout(
        timeout.min(Duration::from_secs(10)),
        read_line(&mut stream, MAX_REQUEST),
    )
    .await;
    let raw_line = match read_res {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(e)) => {
            let mut bytes = serde_json::to_vec(&json!({"error": e.to_string()}))?;
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes).await;
            return Ok(());
        }
        Err(_) => return Ok(()),
    };
    let request: Request = match serde_json::from_slice(&raw_line) {
        Ok(req) => req,
        Err(_) => {
            let mut bytes = serde_json::to_vec(&json!({"error": "invalid query request"}))?;
            bytes.push(b'\n');
            let _ = stream.write_all(&bytes).await;
            return Ok(());
        }
    };
    let is_long_op = request
        .params
        .iter()
        .any(|(k, v)| k == "op" && matches!(v.as_str(), "raw_resolve" | "raw_resolve_batch"));
    let op_timeout = if is_long_op {
        timeout.max(Duration::from_secs(120))
    } else {
        timeout
    };
    let peer_pid = stream.peer_cred().ok().and_then(|peer| peer.pid());
    let (bytes, needs_newline) = match tokio::time::timeout(
        op_timeout,
        forward(
            request,
            peer_pid,
            client,
            url,
            tenant,
            raw_identities,
            raw_resolve_sem,
        ),
    )
    .await
    {
        Ok(Ok(ForwardReply::PreEncoded(raw_bytes))) => (raw_bytes, true),
        Ok(Ok(ForwardReply::Json(value))) => (
            zeroize::Zeroizing::new(serde_json::to_vec(&json!({"result": value}))?),
            true,
        ),
        // Never forward remote error bodies, request parameters or credentials.
        Ok(Err(e)) => (
            zeroize::Zeroizing::new(serde_json::to_vec(&json!({"error": e.to_string()}))?),
            true,
        ),
        Err(_) => (
            zeroize::Zeroizing::new(
                b"{\"error\":\"local query broker operation timed out\"}\n".to_vec(),
            ),
            false,
        ),
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        stream.write_all(&bytes).await?;
        if needs_newline {
            stream.write_all(b"\n").await?;
        }
        Ok::<_, std::io::Error>(())
    })
    .await;
    Ok(())
}

async fn forward(
    request: Request,
    peer_pid: Option<i32>,
    client: &crate::collector::CollectorClient,
    url: &str,
    tenant: &str,
    raw_identities: Option<std::sync::Arc<gently_raw::ReaderIdentities>>,
    raw_resolve_sem: std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<ForwardReply> {
    anyhow::ensure!(
        request.collector_url.trim_end_matches('/') == url,
        "query collector differs from watcher's collector"
    );
    anyhow::ensure!(
        request.tenant_id == tenant,
        "query tenant differs from watcher tenant"
    );
    if request.params.as_slice() == [("op".to_owned(), "resolver_status".to_owned())] {
        return Ok(ForwardReply::Json(resolver_status(
            raw_identities.is_some(),
        )));
    }
    if request
        .params
        .iter()
        .any(|(key, value)| key == "op" && value == "raw_resolve_batch")
    {
        let mut items_json: Option<&str> = None;
        let mut op_count = 0usize;
        for (key, value) in &request.params {
            match key.as_str() {
                "op" if value == "raw_resolve_batch" => op_count += 1,
                "items" if items_json.is_none() => items_json = Some(value.as_str()),
                _ => anyhow::bail!("unsupported raw query parameters"),
            }
        }
        anyhow::ensure!(op_count == 1, "unsupported raw query parameters");
        let items_str = items_json.context("raw_resolve_batch requires items")?;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawBatchItem {
            raw_ref: String,
            device_id: String,
            session_id: String,
            harness: String,
        }
        let items: Vec<RawBatchItem> =
            serde_json::from_str(items_str).context("invalid raw_resolve_batch items")?;
        anyhow::ensure!(
            !items.is_empty() && items.len() <= gently_raw::MAX_BATCH_OBJECTS,
            "raw_resolve_batch item count exceeds limit"
        );
        let mut seen = std::collections::BTreeSet::new();
        for item in &items {
            anyhow::ensure!(
                !item.raw_ref.is_empty()
                    && !item.device_id.is_empty()
                    && !item.session_id.is_empty()
                    && !item.harness.is_empty()
                    && seen.insert(item.raw_ref.as_str()),
                "raw_resolve_batch item is invalid or duplicate"
            );
        }
        let _permit = raw_resolve_sem
            .acquire()
            .await
            .context("raw resolver unavailable")?;
        let result = async {
            let identities = raw_identities.context("raw reader is unavailable")?;
            let mut heads: Vec<gently_raw::RawObject> = Vec::new();
            for item in &items {
                let Some(object) = client.fetch_raw(&item.raw_ref).await? else {
                    continue;
                };
                anyhow::ensure!(
                    object.context.tenant_id == tenant
                        && object.context.raw_ref == item.raw_ref
                        && object.context.device_id == item.device_id
                        && object.context.session_id == item.session_id
                        && object.context.harness == item.harness,
                    "ciphertext object namespace or reference mismatch"
                );
                heads.push(object);
            }
            let opened_heads = if heads.is_empty() {
                Vec::new()
            } else {
                let id_clone = identities.clone();
                tokio::task::spawn_blocking(move || {
                    let refs: Vec<&gently_raw::RawObject> = heads.iter().collect();
                    gently_raw::open_all(&refs, &id_clone)
                })
                .await
                .map_err(|_| anyhow::anyhow!("raw reader task failed"))?
                .map_err(|_| anyhow::anyhow!("raw reader could not resolve this object"))?
            };
            let mut manifests: Vec<(usize, gently_raw::RawChunkManifest)> = Vec::new();
            let mut chunk_objects: Vec<gently_raw::RawObject> = Vec::new();
            let mut seen_chunks = std::collections::BTreeSet::new();
            for (head_idx, head_payload) in opened_heads.iter().enumerate() {
                if let Some(manifest) = gently_raw::chunk_manifest(head_payload)? {
                    anyhow::ensure!(
                        manifest.total_bytes <= gently_raw::MAX_CHUNKED_BYTES,
                        "raw event exceeds the 8 MiB resolution limit"
                    );
                    for chunk in &manifest.chunks {
                        anyhow::ensure!(
                            seen_chunks.insert(chunk.raw_ref.clone())
                                && chunk_objects.len() < gently_raw::MAX_BATCH_OBJECTS,
                            "raw chunk set is invalid"
                        );
                        let chunk_obj = client
                            .fetch_raw(&chunk.raw_ref)
                            .await?
                            .context("raw chunk set is incomplete")?;
                        anyhow::ensure!(
                            chunk_obj.context.tenant_id == head_payload.context.tenant_id
                                && chunk_obj.context.device_id == head_payload.context.device_id
                                && chunk_obj.context.key_epoch == head_payload.context.key_epoch
                                && chunk_obj.context.session_id == head_payload.context.session_id
                                && chunk_obj.context.harness == head_payload.context.harness
                                && chunk_obj.context.event == head_payload.context.event
                                && chunk_obj.context.raw_ref == chunk.raw_ref,
                            "raw chunk context does not match manifest"
                        );
                        chunk_objects.push(chunk_obj);
                    }
                    manifests.push((head_idx, manifest));
                }
            }
            let mut opened_chunks = if chunk_objects.is_empty() {
                std::collections::HashMap::new()
            } else {
                let id_clone = identities.clone();
                let chunk_refs_keys: Vec<String> = chunk_objects
                    .iter()
                    .map(|c| c.context.raw_ref.clone())
                    .collect();
                let unwrapped = tokio::task::spawn_blocking(move || {
                    let refs: Vec<&gently_raw::RawObject> = chunk_objects.iter().collect();
                    gently_raw::open_all(&refs, &id_clone)
                })
                .await
                .map_err(|_| anyhow::anyhow!("raw reader task failed"))?
                .map_err(|_| anyhow::anyhow!("raw reader could not resolve every chunk"))?;
                chunk_refs_keys
                    .into_iter()
                    .zip(unwrapped)
                    .collect::<std::collections::HashMap<_, _>>()
            };
            let manifest_set: std::collections::HashMap<usize, gently_raw::RawChunkManifest> =
                manifests.into_iter().collect();
            let mut resolved_map: std::collections::BTreeMap<String, gently_raw::RawPayload> =
                std::collections::BTreeMap::new();
            for (head_idx, head_payload) in opened_heads.into_iter().enumerate() {
                let final_payload = if let Some(manifest) = manifest_set.get(&head_idx) {
                    let mut pieces = Vec::with_capacity(manifest.chunks.len());
                    for desc in &manifest.chunks {
                        pieces.push(
                            opened_chunks
                                .remove(&desc.raw_ref)
                                .context("raw chunk set is incomplete")?,
                        );
                    }
                    gently_raw::assemble_chunked(&head_payload, &pieces)?
                } else {
                    head_payload
                };
                resolved_map.insert(final_payload.context.raw_ref.clone(), final_payload);
            }
            #[derive(Serialize)]
            struct RawBatchEnvelope<'a> {
                result: &'a std::collections::BTreeMap<String, gently_raw::RawPayload>,
            }
            let encoded = zeroize::Zeroizing::new(
                serde_json::to_vec(&RawBatchEnvelope {
                    result: &resolved_map,
                })
                .context("invalid raw reader response")?,
            );
            drop(resolved_map);
            anyhow::ensure!(
                encoded.len() <= gently_raw::MAX_CHUNKED_BYTES + 2 * 1024 * 1024,
                "raw resolution exceeds the 8 MiB response limit"
            );
            Ok(ForwardReply::PreEncoded(encoded))
        }
        .await;
        tracing::info!(
            peer_pid = peer_pid.unwrap_or(-1),
            outcome = if result.is_ok() { "granted" } else { "failed" },
            "local query broker raw resolution batch"
        );
        return result;
    }
    if request
        .params
        .iter()
        .any(|(key, value)| key == "op" && matches!(value.as_str(), "raw" | "raw_resolve"))
    {
        let raw_ops = request
            .params
            .iter()
            .filter(|(key, value)| key == "op" && matches!(value.as_str(), "raw" | "raw_resolve"))
            .count();
        anyhow::ensure!(raw_ops == 1, "unsupported raw query parameters");
        let is_resolve = ops_raw_resolve(&request.params);
        let mut reference: Option<&str> = None;
        let mut expected_device: Option<&str> = None;
        let mut expected_session: Option<&str> = None;
        let mut expected_harness: Option<&str> = None;
        for (key, value) in &request.params {
            match key.as_str() {
                "op" => {}
                "raw_ref" if reference.is_none() => reference = Some(value.as_str()),
                "device_id" if is_resolve && expected_device.is_none() => {
                    expected_device = Some(value.as_str());
                }
                "session_id" if is_resolve && expected_session.is_none() => {
                    expected_session = Some(value.as_str());
                }
                "harness" if is_resolve && expected_harness.is_none() => {
                    expected_harness = Some(value.as_str());
                }
                _ => anyhow::bail!("unsupported raw query parameters"),
            }
        }
        let reference = reference.context("ciphertext query requires raw_ref")?;
        if is_resolve {
            let expected_device = expected_device
                .filter(|s| !s.is_empty())
                .context("raw resolution requires device_id, session_id, and harness")?;
            let expected_session = expected_session
                .filter(|s| !s.is_empty())
                .context("raw resolution requires device_id, session_id, and harness")?;
            let expected_harness = expected_harness
                .filter(|s| !s.is_empty())
                .context("raw resolution requires device_id, session_id, and harness")?;
            let _permit = raw_resolve_sem
                .acquire()
                .await
                .context("raw resolver unavailable")?;
            let result = async {
                let object = client.fetch_raw(reference).await?;
                let scope = ExpectedRawScope {
                    tenant,
                    raw_ref: reference,
                    device: expected_device,
                    session: expected_session,
                    harness: expected_harness,
                };
                resolve_raw(client, object, scope, raw_identities).await
            }
            .await;
            // Audit every broker-mediated decryption attempt with the calling
            // peer's PID and a fixed outcome; never log raw references or plaintext.
            tracing::info!(
                peer_pid = peer_pid.unwrap_or(-1),
                outcome = if result.is_ok() { "granted" } else { "failed" },
                "local query broker raw resolution"
            );
            return result;
        }
        let object = client.fetch_raw(reference).await?;
        return serde_json::to_value(object)
            .context("invalid ciphertext response")
            .map(ForwardReply::Json);
    }
    validate_read_query(&request.params)?;
    let params: Vec<_> = request
        .params
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    client.query(&params).await.map(ForwardReply::Json)
}

#[derive(Clone, Copy)]
struct ExpectedRawScope<'a> {
    tenant: &'a str,
    raw_ref: &'a str,
    device: &'a str,
    session: &'a str,
    harness: &'a str,
}

async fn resolve_raw_payload(
    client: &crate::collector::CollectorClient,
    object: gently_raw::RawObject,
    scope: ExpectedRawScope<'_>,
    raw_identities: Option<std::sync::Arc<gently_raw::ReaderIdentities>>,
) -> Result<gently_raw::RawPayload> {
    anyhow::ensure!(
        object.context.tenant_id == scope.tenant
            && object.context.raw_ref == scope.raw_ref
            && object.context.device_id == scope.device
            && object.context.session_id == scope.session
            && object.context.harness == scope.harness,
        "ciphertext object namespace or reference mismatch"
    );
    let identities = raw_identities.context("raw reader is unavailable")?;
    let identities_first = identities.clone();
    let object_for_open = object.clone();
    let mut payloads = tokio::task::spawn_blocking(move || {
        gently_raw::open_all(&[&object_for_open], &identities_first)
    })
    .await
    .map_err(|_| anyhow::anyhow!("raw reader task failed"))?
    .map_err(|_| anyhow::anyhow!("raw reader could not resolve this object"))?;
    let manifest_payload = payloads.pop().context("raw reader returned no payload")?;
    if let Some(manifest) = gently_raw::chunk_manifest(&manifest_payload)? {
        anyhow::ensure!(
            manifest.total_bytes <= gently_raw::MAX_CHUNKED_BYTES,
            "raw event exceeds the 8 MiB resolution limit"
        );
        let mut objects = Vec::with_capacity(manifest.chunks.len());
        for chunk in &manifest.chunks {
            let chunk_obj = client
                .fetch_raw(&chunk.raw_ref)
                .await?
                .context("raw chunk set is incomplete")?;
            anyhow::ensure!(
                chunk_obj.context.tenant_id == manifest_payload.context.tenant_id
                    && chunk_obj.context.device_id == manifest_payload.context.device_id
                    && chunk_obj.context.key_epoch == manifest_payload.context.key_epoch
                    && chunk_obj.context.session_id == manifest_payload.context.session_id
                    && chunk_obj.context.harness == manifest_payload.context.harness
                    && chunk_obj.context.event == manifest_payload.context.event
                    && chunk_obj.context.raw_ref == chunk.raw_ref,
                "raw chunk context does not match manifest"
            );
            objects.push(chunk_obj);
        }
        let identities_chunks = identities.clone();
        let chunks = tokio::task::spawn_blocking(move || {
            let refs: Vec<&gently_raw::RawObject> = objects.iter().collect();
            gently_raw::open_all(&refs, &identities_chunks)
        })
        .await
        .map_err(|_| anyhow::anyhow!("raw reader task failed"))?
        .map_err(|_| anyhow::anyhow!("raw reader could not resolve every chunk"))?;
        Ok(gently_raw::assemble_chunked(&manifest_payload, &chunks)?)
    } else {
        Ok(manifest_payload)
    }
}

async fn resolve_raw(
    client: &crate::collector::CollectorClient,
    object: Option<gently_raw::RawObject>,
    scope: ExpectedRawScope<'_>,
    raw_identities: Option<std::sync::Arc<gently_raw::ReaderIdentities>>,
) -> Result<ForwardReply> {
    let Some(object) = object else {
        return Ok(ForwardReply::Json(Value::Null));
    };
    let payload = resolve_raw_payload(client, object, scope, raw_identities).await?;
    #[derive(Serialize)]
    struct RawResultEnvelope<'a> {
        result: &'a gently_raw::RawPayload,
    }
    let encoded = zeroize::Zeroizing::new(
        serde_json::to_vec(&RawResultEnvelope { result: &payload })
            .context("invalid raw reader response")?,
    );
    drop(payload);
    anyhow::ensure!(
        encoded.len() <= gently_raw::MAX_CHUNKED_BYTES + 64,
        "raw resolution exceeds the 8 MiB response limit"
    );
    Ok(ForwardReply::PreEncoded(encoded))
}

/// What a watcher answers for an op it does not relay; an older watcher
/// says this for ops added after it was built.
const UNSUPPORTED_OPERATION: &str = "query operation is not read-only";

/// The local watcher does not relay this query operation: it predates it.
#[derive(Debug)]
pub struct UnsupportedQueryOperation;
impl std::fmt::Display for UnsupportedQueryOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(UNSUPPORTED_OPERATION)
    }
}
impl std::error::Error for UnsupportedQueryOperation {}

/// A relayed read must be one known read-only op with known parameters.
fn validate_read_query(params: &[(String, String)]) -> Result<()> {
    let ops: Vec<_> = params.iter().filter(|(key, _)| key == "op").collect();
    anyhow::ensure!(
        ops.len() == 1
            && matches!(
                ops[0].1.as_str(),
                "traces" | "trace" | "turns" | "spans" | "search_metadata" | "stats" | "usage"
            ),
        UNSUPPORTED_OPERATION
    );
    for (key, _) in params {
        anyhow::ensure!(
            matches!(
                key.as_str(),
                "op" | "trace_id"
                    | "turn_id"
                    | "session_id"
                    | "harness"
                    | "tool_name"
                    | "tool_category"
                    | "name"
                    | "status"
                    | "kind"
                    | "since"
                    | "until"
                    | "limit"
                    | "offset"
                    | "order"
                    | "page"
                    | "cursor"
                    | "group_by"
                    | "model"
                    | "agent"
                    | "cwd"
                    | "device_id"
                    | "has_errors"
                    | "min_turns"
                    | "query"
                    | "include_hooks"
            ),
            "unsupported query parameter"
        );
    }
    Ok(())
}

fn ops_raw_resolve(params: &[(String, String)]) -> bool {
    params
        .iter()
        .any(|(key, value)| key == "op" && value == "raw_resolve")
}

fn resolver_status(unlocked: bool) -> Value {
    json!({"raw_resolution": if unlocked { "unlocked" } else { "locked" }})
}

/// Ask the watcher, then blame the right component: a failed exchange is the
/// watcher's, while an error or result it relays came from the collector or
/// the query itself.
pub async fn query<T: for<'de> Deserialize<'de>>(
    path: &Path,
    base: &str,
    tenant: &str,
    params: &[(&str, String)],
    timeout: Duration,
) -> Result<T> {
    let response = exchange(path, base, tenant, params, timeout)
        .await
        .context(QueryFailure::WatcherUnavailable)?;
    relayed(response)
}

/// Ask the watcher to decrypt a raw object, decoding directly from the
/// zeroized response line without allocating an intermediate `Value`.
pub async fn query_raw_payload(
    path: &Path,
    base: &str,
    tenant: &str,
    params: &[(&str, String)],
    timeout: Duration,
) -> Result<Option<gently_raw::RawPayload>> {
    #[derive(Deserialize)]
    struct RawReply {
        #[serde(default)]
        result: Option<Option<gently_raw::RawPayload>>,
        #[serde(default)]
        error: Option<String>,
    }
    let raw_line = exchange_raw(path, base, tenant, params, timeout)
        .await
        .context(QueryFailure::WatcherUnavailable)?;
    let parsed: RawReply = serde_json::from_slice(&raw_line)
        .map_err(|_| anyhow::anyhow!("invalid local query response"))
        .context(QueryFailure::WatcherRelayed)?;
    if let Some(error) = parsed.error {
        return Err(relayed_error(&error));
    }
    match parsed.result {
        Some(opt) => Ok(opt),
        None => Err(anyhow::anyhow!("query response missing result"))
            .context(QueryFailure::WatcherRelayed),
    }
}

/// Ask the watcher to decrypt a batch of raw objects in a single reader session,
/// decoding directly from the zeroized response line.
pub async fn query_raw_payload_batch(
    path: &Path,
    base: &str,
    tenant: &str,
    items: &[(&str, &str, &str, &str)],
    timeout: Duration,
) -> Result<std::collections::BTreeMap<String, gently_raw::RawPayload>> {
    #[derive(Serialize)]
    struct Item<'a> {
        raw_ref: &'a str,
        device_id: &'a str,
        session_id: &'a str,
        harness: &'a str,
    }
    #[derive(Deserialize)]
    struct BatchReply {
        #[serde(default)]
        result: Option<std::collections::BTreeMap<String, gently_raw::RawPayload>>,
        #[serde(default)]
        error: Option<String>,
    }
    let payload_items: Vec<Item<'_>> = items
        .iter()
        .map(|&(raw_ref, device_id, session_id, harness)| Item {
            raw_ref,
            device_id,
            session_id,
            harness,
        })
        .collect();
    let params = [
        ("op", "raw_resolve_batch".to_owned()),
        ("items", serde_json::to_string(&payload_items)?),
    ];
    let raw_line = exchange_raw(path, base, tenant, &params, timeout)
        .await
        .context(QueryFailure::WatcherUnavailable)?;
    let parsed: BatchReply = serde_json::from_slice(&raw_line)
        .map_err(|_| anyhow::anyhow!("invalid local query response"))
        .context(QueryFailure::WatcherRelayed)?;
    if let Some(error) = parsed.error {
        return Err(relayed_error(&error));
    }
    parsed
        .result
        .context("query response missing result")
        .context(QueryFailure::WatcherRelayed)
}

async fn exchange_raw(
    path: &Path,
    base: &str,
    tenant: &str,
    params: &[(&str, String)],
    timeout: Duration,
) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    validate_socket(path)?;
    tokio::time::timeout(timeout, async {
        let mut stream = UnixStream::connect(path)
            .await
            .context("local query watcher is unavailable")?;
        anyhow::ensure!(
            stream
                .peer_cred()
                .context("cannot verify local query watcher")?
                .uid()
                == unsafe { libc::geteuid() },
            "local query watcher belongs to another user"
        );
        let request = Request {
            collector_url: base.strip_suffix("/v1/query").unwrap_or(base).into(),
            tenant_id: tenant.into(),
            params: params
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        };
        let mut bytes = serde_json::to_vec(&request)?;
        anyhow::ensure!(
            (bytes.len() as u64) < MAX_REQUEST,
            "query request too large"
        );
        bytes.push(b'\n');
        stream.write_all(&bytes).await?;
        read_line(&mut stream, MAX_RESPONSE).await
    })
    .await
    .context("local query watcher timed out")?
}

async fn exchange(
    path: &Path,
    base: &str,
    tenant: &str,
    params: &[(&str, String)],
    timeout: Duration,
) -> Result<Reply> {
    let raw_line = exchange_raw(path, base, tenant, params, timeout).await?;
    let response = crate::json_fidelity::parse_bytes(&raw_line)?;
    Reply::decode(response)
}

/// A well-formed watcher reply: the collector's result, or a relayed error.
#[derive(Debug)]
enum Reply {
    Result(Value),
    Error(String),
}

impl Reply {
    fn decode(mut response: Value) -> Result<Self> {
        if let Some(error) = response.get("error").and_then(Value::as_str) {
            return Ok(Self::Error(error.into()));
        }
        response
            .get_mut("result")
            .map(|result| Self::Result(result.take()))
            .context("query response missing result")
    }
}

fn relayed_error(error: &str) -> anyhow::Error {
    match error {
        "raw reader is unavailable" => QueryFailure::ReaderUnavailable.into(),
        "raw reader could not resolve this object" | "raw reader could not resolve every chunk" => {
            QueryFailure::RawDecrypt.into()
        }
        "raw event exceeds the 8 MiB resolution limit"
        | "raw resolution exceeds the 8 MiB response limit" => QueryFailure::RawBudget.into(),
        other => restored(other).context(QueryFailure::WatcherRelayed),
    }
}

fn relayed<T: for<'de> Deserialize<'de>>(reply: Reply) -> Result<T> {
    match reply {
        Reply::Error(error) => Err(relayed_error(&error)),
        Reply::Result(result) => serde_json::from_value(result)
            .map_err(|_| anyhow::anyhow!("invalid local query response"))
            .context(QueryFailure::WatcherRelayed),
    }
}

/// The watcher reports errors as text; restore the ones readers act on (a
/// changed trace, and parameters or operations an older peer predates), so
/// the relayed category wraps them without hiding their type.
fn restored(error: &str) -> anyhow::Error {
    match error {
        "unsupported query parameter" => UnsupportedQueryParameter.into(),
        crate::collector::TraceChanged::MESSAGE => crate::collector::TraceChanged.into(),
        crate::collector::QueryNotFound::MESSAGE => crate::collector::QueryNotFound.into(),
        UNSUPPORTED_OPERATION => UnsupportedQueryOperation.into(),
        other => anyhow::anyhow!("{other}"),
    }
}

#[cfg(test)]
mod read_query_tests {
    use super::validate_read_query;

    fn p(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(k, x)| (k.to_string(), x.to_string()))
            .collect()
    }

    #[test]
    fn usage_queries_are_read_only_with_their_own_parameters() {
        assert!(validate_read_query(&p(&[
            ("op", "usage"),
            ("group_by", "model,day"),
            ("since", "1"),
            ("model", "m"),
            ("agent", "main"),
            ("cwd", "/w"),
            ("order", "tokens"),
            ("limit", "5")
        ]))
        .is_ok());
        assert!(validate_read_query(&p(&[("op", "usage"), ("price", "1")])).is_err());
    }

    #[test]
    fn relayed_errors_keep_the_types_readers_act_on() {
        let restored = |text: &str| super::restored(text);
        assert!(
            restored("collector query returned HTTP 404").is::<crate::collector::QueryNotFound>()
        );
        assert!(
            restored("query operation is not read-only").is::<super::UnsupportedQueryOperation>()
        );
        assert!(restored("unsupported query parameter").is::<super::UnsupportedQueryParameter>());
    }

    #[test]
    fn turn_queries_are_read_only_and_turn_id_is_an_accepted_parameter() {
        assert!(validate_read_query(&p(&[
            ("op", "turns"),
            ("trace_id", "t"),
            ("turn_id", "x"),
            ("limit", "5")
        ]))
        .is_ok());
        assert!(
            validate_read_query(&p(&[("op", "turns"), ("tenant_id", "other")]))
                .unwrap_err()
                .to_string()
                .contains("unsupported query parameter")
        );
        assert!(validate_read_query(&p(&[("op", "write")]))
            .unwrap_err()
            .to_string()
            .contains("not read-only"));
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;

    fn category(error: &anyhow::Error) -> Option<&QueryFailure> {
        error.downcast_ref::<QueryFailure>()
    }

    #[test]
    fn resolver_status_has_a_stable_machine_readable_shape() {
        assert_eq!(resolver_status(true), json!({"raw_resolution": "unlocked"}));
        assert_eq!(resolver_status(false), json!({"raw_resolution": "locked"}));
    }

    /// A healthy watcher that answers one request with a fixed reply line.
    async fn watcher(reply: &'static str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("query.sock");
        let listener = UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_line(&mut stream, MAX_REQUEST).await;
            stream.write_all(reply.as_bytes()).await.unwrap();
        });
        (dir, path)
    }

    async fn ask(path: &Path) -> Result<Vec<Value>> {
        query(
            path,
            "https://synthetic.invalid",
            "personal",
            &[("op", "traces".into())],
            Duration::from_secs(5),
        )
        .await
    }

    #[tokio::test]
    async fn a_missing_watcher_is_the_watchers_failure() {
        let dir = tempfile::tempdir().unwrap();
        let error = ask(&dir.path().join("query.sock")).await.unwrap_err();
        assert!(matches!(
            category(&error),
            Some(QueryFailure::WatcherUnavailable)
        ));
    }

    #[tokio::test]
    async fn errors_relayed_by_a_healthy_watcher_are_not_blamed_on_it() {
        for reply in [
            "{\"error\":\"collector query transport failed\"}\n",
            "{\"result\":\"not a row list\"}\n",
        ] {
            let (_dir, path) = watcher(reply).await;
            let error = ask(&path).await.unwrap_err();
            assert!(
                matches!(category(&error), Some(QueryFailure::WatcherRelayed)),
                "{reply}"
            );
        }
    }

    #[tokio::test]
    async fn a_malformed_watcher_reply_is_the_watchers_failure() {
        for reply in ["{\"neither\":true}\n", "not json\n", "{\"result\":[]}"] {
            let (_dir, path) = watcher(reply).await;
            let error = ask(&path).await.unwrap_err();
            assert!(
                matches!(category(&error), Some(QueryFailure::WatcherUnavailable)),
                "{reply}"
            );
        }
    }

    #[tokio::test]
    async fn relayed_errors_the_trace_reader_acts_on_keep_their_type() {
        for (reply, changed) in [
            ("{\"error\":\"unsupported query parameter\"}\n", false),
            (
                "{\"error\":\"trace changed during pagination; repeat the query\"}\n",
                true,
            ),
        ] {
            let (_dir, path) = watcher(reply).await;
            let error = ask(&path).await.unwrap_err();
            assert!(
                matches!(category(&error), Some(QueryFailure::WatcherRelayed)),
                "{reply}"
            );
            assert_eq!(error.is::<crate::collector::TraceChanged>(), changed);
            assert_eq!(error.is::<UnsupportedQueryParameter>(), !changed);
        }
    }

    #[tokio::test]
    async fn a_healthy_watcher_returns_the_collector_result() {
        let (_dir, path) = watcher("{\"result\":[]}\n").await;
        assert!(ask(&path).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn local_unix_peer_cred_exposes_calling_pid_for_broker_audit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let connect = UnixStream::connect(&path);
        let accept = listener.accept();
        let (_client, (server, _)) = tokio::try_join!(connect, accept).unwrap();
        let pid = server.peer_cred().unwrap().pid();
        assert_eq!(pid, Some(std::process::id() as libc::pid_t));
    }

    #[test]
    fn validate_socket_rejects_relative_paths() {
        assert!(validate_socket(Path::new("query.sock")).is_err());
        assert!(validate_socket(Path::new("./tenants/personal/query.sock")).is_err());
    }
}

#[cfg(test)]
mod retry_tests {
    #[tokio::test]
    async fn transient_accept_errors_do_not_stop_the_broker() {
        let mut calls = 0;
        let accepted = super::accept_with_retry(|| {
            calls += 1;
            std::future::ready(match calls {
                1 => Err(std::io::Error::from(std::io::ErrorKind::Interrupted)),
                2 => Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted)),
                3 => Err(std::io::Error::from_raw_os_error(libc::EMFILE)),
                _ => Ok("accepted synthetic connection"),
            })
        })
        .await;
        assert_eq!(accepted, "accepted synthetic connection");
        assert_eq!(calls, 4);
    }
}
