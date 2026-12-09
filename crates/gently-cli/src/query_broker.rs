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
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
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

const MAX_REQUEST: u64 = 64 * 1024;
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
        // Ensure a crash while holding decrypted identities or the ephemeral
        // in-memory FTS5 index can never dump plaintext into a core file.
        let _ = disable_core_dumps();
        let listener = UnixListener::from_std(self.listener.try_clone()?)?;
        let timeout = Duration::from_secs(cfg.query_timeout_secs.max(1));
        let client = std::sync::Arc::new(crate::collector::CollectorClient::new(
            &cfg.collector_url,
            cfg.query_token(),
            &cfg.tenant_id,
            cfg.query_timeout_secs.max(1),
        )?);
        let search_index = std::sync::Arc::new(std::sync::Mutex::new(
            None::<crate::search_index::InMemorySearchIndex>,
        ));
        let index_epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let index_op_lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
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
                    let search_index = search_index.clone();
                    let index_epoch = index_epoch.clone();
                    let index_op_lock = index_op_lock.clone();
                    requests.spawn(async move {
                        let _ = respond(
                            stream,
                            &client,
                            &url,
                            &tenant,
                            raw_identities,
                            search_index,
                            index_epoch,
                            index_op_lock,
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

fn disable_core_dumps() -> Result<()> {
    let limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    anyhow::ensure!(
        unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limit) } == 0,
        "failed to disable core dumps"
    );
    Ok(())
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

async fn read_line(stream: impl tokio::io::AsyncRead + Unpin, cap: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    BufReader::new(stream.take(cap + 1))
        .read_until(b'\n', &mut bytes)
        .await?;
    anyhow::ensure!(
        bytes.len() as u64 <= cap && bytes.last() == Some(&b'\n'),
        "invalid query message size or framing"
    );
    Ok(bytes)
}

#[allow(clippy::too_many_arguments)]
async fn respond(
    mut stream: UnixStream,
    client: &crate::collector::CollectorClient,
    url: &str,
    tenant: &str,
    raw_identities: Option<std::sync::Arc<gently_raw::ReaderIdentities>>,
    search_index: std::sync::Arc<
        std::sync::Mutex<Option<crate::search_index::InMemorySearchIndex>>,
    >,
    index_epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    index_op_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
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
    let is_fts_index = request
        .params
        .iter()
        .any(|(k, v)| k == "op" && v == "fts_index");
    let op_timeout = if is_fts_index {
        timeout.max(Duration::from_secs(120))
    } else {
        timeout
    };
    let peer_pid = stream.peer_cred().ok().and_then(|peer| peer.pid());
    let response = match tokio::time::timeout(
        op_timeout,
        forward(
            request,
            peer_pid,
            client,
            url,
            tenant,
            raw_identities.as_deref(),
            &search_index,
            &index_epoch,
            &index_op_lock,
        ),
    )
    .await
    {
        Ok(Ok(value)) => json!({"result": value}),
        // Never forward remote error bodies, request parameters or credentials.
        Ok(Err(e)) => json!({"error": e.to_string()}),
        Err(_) => json!({"error": "local query broker operation timed out"}),
    };
    let mut bytes = serde_json::to_vec(&response)?;
    bytes.push(b'\n');
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.write_all(&bytes)).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn forward(
    request: Request,
    peer_pid: Option<i32>,
    client: &crate::collector::CollectorClient,
    url: &str,
    tenant: &str,
    raw_identities: Option<&gently_raw::ReaderIdentities>,
    search_index: &std::sync::Mutex<Option<crate::search_index::InMemorySearchIndex>>,
    index_epoch: &std::sync::atomic::AtomicU64,
    index_op_lock: &tokio::sync::Mutex<()>,
) -> Result<Value> {
    anyhow::ensure!(
        request.collector_url.trim_end_matches('/') == url,
        "query collector differs from watcher's collector"
    );
    anyhow::ensure!(
        request.tenant_id == tenant,
        "query tenant differs from watcher tenant"
    );
    if request.params.as_slice() == [("op".to_owned(), "resolver_status".to_owned())] {
        return Ok(resolver_status(raw_identities.is_some()));
    }
    if request.params.as_slice() == [("op".to_owned(), "fts_status".to_owned())] {
        let guard = search_index
            .lock()
            .map_err(|_| anyhow::anyhow!("in-memory search index lock poisoned"))?;
        return match guard.as_ref() {
            Some(idx) => idx.status(tenant, raw_identities.is_some()),
            None => Ok(crate::search_index::empty_status(raw_identities.is_some())),
        };
    }
    if request.params.as_slice() == [("op".to_owned(), "fts_clear".to_owned())] {
        // Bump epoch BEFORE clearing so any concurrent fts_index build observes
        // the clear and aborts instead of repopulating plaintext into RAM.
        index_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        {
            let mut guard = search_index
                .lock()
                .map_err(|_| anyhow::anyhow!("in-memory search index lock poisoned"))?;
            *guard = None;
        }
        tracing::info!(
            peer_pid = peer_pid.unwrap_or(-1),
            outcome = "cleared",
            "local query broker ephemeral fts index"
        );
        return Ok(json!({"cleared": true, "ephemeral": true}));
    }
    if request
        .params
        .iter()
        .any(|(k, v)| k == "op" && v == "fts_index")
    {
        let result = handle_fts_index(
            &request.params,
            client,
            tenant,
            raw_identities,
            search_index,
            index_epoch,
            index_op_lock,
        )
        .await;
        tracing::info!(
            peer_pid = peer_pid.unwrap_or(-1),
            outcome = if result.is_ok() { "granted" } else { "failed" },
            "local query broker ephemeral fts index build"
        );
        return result;
    }
    if request
        .params
        .iter()
        .any(|(k, v)| k == "op" && v == "fts_search")
    {
        let result = handle_fts_search(&request.params, tenant, raw_identities, search_index);
        tracing::info!(
            peer_pid = peer_pid.unwrap_or(-1),
            outcome = if result.is_ok() { "granted" } else { "failed" },
            "local query broker ephemeral fts search"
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
        anyhow::ensure!(
            request.params.len() == 2 && raw_ops == 1,
            "unsupported raw query parameters"
        );
        let reference = request
            .params
            .iter()
            .find(|(key, _)| key == "raw_ref")
            .context("ciphertext query requires raw_ref")?;
        if ops_raw_resolve(&request.params) {
            let result = async {
                let object = client.fetch_raw(&reference.1).await?;
                resolve_raw(client, object, raw_identities).await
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
        let object = client.fetch_raw(&reference.1).await?;
        return serde_json::to_value(object).context("invalid ciphertext response");
    }
    validate_read_query(&request.params)?;
    let params: Vec<_> = request
        .params
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    client.query(&params).await
}

fn param_value<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

async fn handle_fts_index(
    params: &[(String, String)],
    client: &crate::collector::CollectorClient,
    tenant: &str,
    raw_identities: Option<&gently_raw::ReaderIdentities>,
    search_index: &std::sync::Mutex<Option<crate::search_index::InMemorySearchIndex>>,
    index_epoch: &std::sync::atomic::AtomicU64,
    index_op_lock: &tokio::sync::Mutex<()>,
) -> Result<Value> {
    let identities = raw_identities.context("raw reader is unavailable")?;
    let mut seen_keys = std::collections::BTreeSet::new();
    for (key, _) in params {
        anyhow::ensure!(
            matches!(
                key.as_str(),
                "op" | "harness" | "cwd" | "since" | "until" | "limit" | "rebuild"
            ) && seen_keys.insert(key.as_str()),
            "unsupported query parameter"
        );
    }
    anyhow::ensure!(seen_keys.contains("op"), "unsupported query parameter");

    let _op_guard = index_op_lock
        .try_lock()
        .map_err(|_| anyhow::anyhow!("in-memory index build already in progress"))?;

    let limit = match param_value(params, "limit") {
        Some(raw) => raw
            .parse::<u32>()
            .map_err(|_| anyhow::anyhow!("unsupported query parameter"))?
            .clamp(1, 500),
        None => 50,
    };
    let rebuild = match param_value(params, "rebuild") {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => anyhow::bail!("unsupported query parameter"),
    };

    let start_epoch = index_epoch.load(std::sync::atomic::Ordering::SeqCst);

    let mut trace_params: Vec<(&str, String)> = vec![
        ("op", "traces".into()),
        ("limit", limit.to_string()),
        ("order", "last_activity_desc".into()),
    ];
    for key in ["harness", "cwd", "since", "until"] {
        if let Some(val) = param_value(params, key).filter(|s| !s.is_empty()) {
            trace_params.push((key, val.to_string()));
        }
    }
    let traces_val = client.query(&trace_params).await?;
    let traces: Vec<crate::query_client::TraceSummary> =
        serde_json::from_value(traces_val).context("invalid traces response")?;

    {
        anyhow::ensure!(
            index_epoch.load(std::sync::atomic::Ordering::SeqCst) == start_epoch,
            "in-memory search index was cleared during build"
        );
        let mut guard = search_index
            .lock()
            .map_err(|_| anyhow::anyhow!("in-memory search index lock poisoned"))?;
        if rebuild || guard.is_none() {
            *guard = Some(crate::search_index::InMemorySearchIndex::new()?);
        }
    }

    let mut traces_indexed = 0usize;
    let mut spans_indexed = 0usize;
    let mut raw_skipped = 0usize;
    let mut capped = false;

    for trace in &traces {
        anyhow::ensure!(
            index_epoch.load(std::sync::atomic::Ordering::SeqCst) == start_epoch,
            "in-memory search index was cleared during build"
        );
        let already_capped = {
            let guard = search_index
                .lock()
                .map_err(|_| anyhow::anyhow!("in-memory search index lock poisoned"))?;
            guard.as_ref().is_some_and(|i| i.is_capped())
        };
        if already_capped {
            capped = true;
            break;
        }
        let mut rows = match fetch_trace_rows_for_index(client, &trace.trace_id).await {
            Ok(rows) => rows,
            Err(_) => continue,
        };
        // Reject collector rows that carry prohibited unencrypted raw fields.
        for row in &rows {
            for blob in [row.attrs_json.as_deref(), row.resource_json.as_deref()]
                .into_iter()
                .flatten()
            {
                crate::query_client::validate_public_attributes(blob)?;
            }
        }
        let mut refs = std::collections::BTreeSet::new();
        for row in &rows {
            if let Ok(found) = crate::local_raw::row_references(row) {
                for r in found {
                    refs.insert(r);
                }
            }
        }
        let mut payloads = std::collections::BTreeMap::new();
        let mut trace_payload_bytes = 0usize;
        for r in refs {
            if trace_payload_bytes >= crate::search_index::MAX_INDEX_TEXT_BYTES {
                capped = true;
                break;
            }
            match client.fetch_raw(&r).await {
                Ok(object) => match resolve_raw_payload(client, object, Some(identities)).await {
                    Ok(payload) => {
                        if payload.context.tenant_id == tenant && payload.context.raw_ref == r {
                            let added: usize = payload.fields.values().map(String::len).sum();
                            trace_payload_bytes = trace_payload_bytes.saturating_add(added);
                            payloads.insert(r, payload);
                        } else {
                            raw_skipped += 1;
                        }
                    }
                    Err(_) => raw_skipped += 1,
                },
                Err(_) => raw_skipped += 1,
            }
        }
        for row in &mut rows {
            if let Ok(found) = crate::local_raw::row_references(row) {
                for r in found {
                    if let Some(payload) = payloads.get(&r) {
                        let _ = crate::local_raw::resolve_payload(tenant, row, payload);
                    }
                }
            }
        }
        let (added, hit_cap) = {
            let mut guard = search_index
                .lock()
                .map_err(|_| anyhow::anyhow!("in-memory search index lock poisoned"))?;
            anyhow::ensure!(
                index_epoch.load(std::sync::atomic::Ordering::SeqCst) == start_epoch,
                "in-memory search index was cleared during build"
            );
            let idx = guard
                .as_mut()
                .context("in-memory search index was cleared during build")?;
            idx.upsert_trace(tenant, trace.cwd.as_deref(), &rows)?
        };
        spans_indexed += added;
        traces_indexed += 1;
        if hit_cap {
            capped = true;
            break;
        }
    }

    if spans_indexed == 0 && raw_skipped > 0 {
        anyhow::bail!("raw reader could not resolve indexed objects");
    }

    let (total_spans, total_traces, approx_text_bytes) = {
        let mut guard = search_index
            .lock()
            .map_err(|_| anyhow::anyhow!("in-memory search index lock poisoned"))?;
        anyhow::ensure!(
            index_epoch.load(std::sync::atomic::Ordering::SeqCst) == start_epoch,
            "in-memory search index was cleared during build"
        );
        let idx = guard
            .as_mut()
            .context("in-memory search index was cleared during build")?;
        idx.mark_indexed_now()?;
        let (ts, tt) = idx.counts(tenant)?;
        (ts, tt, idx.approx_text_bytes())
    };

    Ok(json!({
        "ephemeral": true,
        "storage": "broker_memory_only",
        "traces_indexed": traces_indexed,
        "spans_indexed": spans_indexed,
        "total_spans": total_spans,
        "total_traces": total_traces,
        "approx_text_bytes": approx_text_bytes,
        "capped": capped,
        "raw_skipped": raw_skipped,
    }))
}

async fn fetch_trace_rows_for_index(
    client: &crate::collector::CollectorClient,
    trace_id: &str,
) -> Result<Vec<crate::query_client::SpanRow>> {
    let mut rows = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..250 {
        let mut params = vec![
            ("op", "trace".to_string()),
            ("trace_id", trace_id.to_string()),
            ("page", "1".to_string()),
            ("limit", "100".to_string()),
        ];
        if let Some(c) = &cursor {
            params.push(("cursor", c.clone()));
        }
        let val: Value = client.query(&params).await?;
        if let Ok(page) = serde_json::from_value::<crate::query_client::TracePage>(val.clone()) {
            rows.extend(page.rows);
            if page.complete
                || page.next_cursor.is_none()
                || rows.len() >= crate::search_index::MAX_INDEXED_SPANS
            {
                break;
            }
            cursor = page.next_cursor;
        } else {
            let legacy: Vec<crate::query_client::SpanRow> = serde_json::from_value(val)?;
            rows.extend(legacy);
            break;
        }
    }
    Ok(rows)
}

fn handle_fts_search(
    params: &[(String, String)],
    tenant: &str,
    raw_identities: Option<&gently_raw::ReaderIdentities>,
    search_index: &std::sync::Mutex<Option<crate::search_index::InMemorySearchIndex>>,
) -> Result<Value> {
    anyhow::ensure!(raw_identities.is_some(), "raw reader is unavailable");
    let mut seen_keys = std::collections::BTreeSet::new();
    for (key, _) in params {
        anyhow::ensure!(
            matches!(
                key.as_str(),
                "op" | "query"
                    | "trace_id"
                    | "session_id"
                    | "harness"
                    | "cwd"
                    | "tool_name"
                    | "tool_category"
                    | "status"
                    | "since"
                    | "until"
                    | "limit"
            ) && seen_keys.insert(key.as_str()),
            "unsupported query parameter"
        );
    }
    anyhow::ensure!(seen_keys.contains("op"), "unsupported query parameter");
    let query = crate::explore::validate_search_query(param_value(params, "query").unwrap_or(""))?;
    let limit = match param_value(params, "limit") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| anyhow::anyhow!("unsupported query parameter"))?
            .clamp(1, 100),
        None => 20,
    };
    let req = crate::explore::ContentSearchRequest {
        query,
        regex: false,
        case_sensitive: false,
        trace_id: param_value(params, "trace_id").map(str::to_string),
        session_id: param_value(params, "session_id").map(str::to_string),
        harness: param_value(params, "harness").map(str::to_string),
        cwd: param_value(params, "cwd").map(str::to_string),
        tool_name: param_value(params, "tool_name").map(str::to_string),
        tool_category: param_value(params, "tool_category").map(str::to_string),
        status: param_value(params, "status").map(str::to_string),
        since: param_value(params, "since").map(str::to_string),
        until: param_value(params, "until").map(str::to_string),
        limit,
        max_spans: 0,
    };
    let guard = search_index
        .lock()
        .map_err(|_| anyhow::anyhow!("in-memory search index lock poisoned"))?;
    match guard.as_ref() {
        Some(idx) => idx.search(tenant, &req),
        None => Ok(json!({
            "indexed": false,
            "ephemeral": true,
            "storage": "broker_memory_only",
        })),
    }
}

async fn resolve_raw_payload(
    client: &crate::collector::CollectorClient,
    object: Option<gently_raw::RawObject>,
    raw_identities: Option<&gently_raw::ReaderIdentities>,
) -> Result<gently_raw::RawPayload> {
    let object = object.context("ciphertext object was not found")?;
    let identities = raw_identities.context("raw reader is unavailable")?;
    let mut payloads = gently_raw::open_all(&[&object], identities)
        .map_err(|_| anyhow::anyhow!("raw reader could not resolve this object"))?;
    let manifest_payload = payloads.pop().context("raw reader returned no payload")?;
    if let Some(manifest) = gently_raw::chunk_manifest(&manifest_payload)? {
        anyhow::ensure!(
            manifest.total_bytes <= gently_raw::MAX_CHUNKED_BYTES,
            "raw event exceeds the 8 MiB resolution limit"
        );
        let mut objects = Vec::with_capacity(manifest.chunks.len());
        for chunk in &manifest.chunks {
            let object = client
                .fetch_raw(&chunk.raw_ref)
                .await?
                .context("raw chunk set is incomplete")?;
            objects.push(object);
        }
        let refs: Vec<&gently_raw::RawObject> = objects.iter().collect();
        let chunks = gently_raw::open_all(&refs, identities)
            .map_err(|_| anyhow::anyhow!("raw reader could not resolve every chunk"))?;
        Ok(gently_raw::assemble_chunked(&manifest_payload, &chunks)?)
    } else {
        Ok(manifest_payload)
    }
}

async fn resolve_raw(
    client: &crate::collector::CollectorClient,
    object: Option<gently_raw::RawObject>,
    raw_identities: Option<&gently_raw::ReaderIdentities>,
) -> Result<Value> {
    let payload = resolve_raw_payload(client, object, raw_identities).await?;
    let response = serde_json::to_value(payload).context("invalid raw reader response")?;
    anyhow::ensure!(
        serde_json::to_vec(&response)?.len() <= gently_raw::MAX_CHUNKED_BYTES,
        "raw resolution exceeds the 8 MiB response limit"
    );
    Ok(response)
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
                "traces" | "trace" | "turns" | "spans" | "stats" | "usage"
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

async fn exchange(
    path: &Path,
    base: &str,
    tenant: &str,
    params: &[(&str, String)],
    timeout: Duration,
) -> Result<Reply> {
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
        let response =
            crate::json_fidelity::parse_bytes(&read_line(&mut stream, MAX_RESPONSE).await?)?;
        Reply::decode(response)
    })
    .await
    .context("local query watcher timed out")?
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

fn relayed<T: for<'de> Deserialize<'de>>(reply: Reply) -> Result<T> {
    match reply {
        Reply::Error(error) => Err(restored(&error).context(QueryFailure::WatcherRelayed)),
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
