//! Drain the local outbox once, or keep one authenticated exporter running.
//!
//! A process-wide advisory lock prevents concurrent exporters. Successful
//! delivery deletes rows; credential failures preserve them and stop, while
//! transient failures back off. Collector ingestion is idempotent, so stopping
//! an in-flight send safely leaves its rows queued for the next exporter.

use crate::config::Config;
use anyhow::{Context, Result};
use fs4::fs_std::FileExt;
use gently_export::{drain, ExportError, Http2Transport, PreferQuic, QuicTransport, Transport};
use gently_store::Store;
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_ATTEMPTS: u32 = 3;
const BACKOFF_BASE: Duration = Duration::from_millis(250);
const WATCH_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Export never discards queued history: rows leave the outbox only once
/// delivered, or into quarantine where they are retained.
pub fn run(retry_raw_quarantine: bool) -> Result<()> {
    run_mode(None, false, retry_raw_quarantine, None)
}

/// Unlock credentials once in a foreground launcher, then drain new hook rows.
pub fn watch(
    interval_secs: u64,
    serve_queries: bool,
    retry_raw_quarantine: bool,
    identity_fd: Option<i32>,
) -> Result<()> {
    run_mode(
        Some(Duration::from_secs(interval_secs.max(1))),
        serve_queries,
        retry_raw_quarantine,
        identity_fd,
    )
}

fn run_mode(
    watch_interval: Option<Duration>,
    serve_queries: bool,
    retry_raw_quarantine: bool,
    identity_fd: Option<i32>,
) -> Result<()> {
    #[cfg(not(unix))]
    anyhow::ensure!(!serve_queries, "local query sockets require Unix");
    #[cfg(unix)]
    let claimed_identity_file = identity_fd.map(claim_identity_fd).transpose()?;
    let _ = crate::disable_core_dumps();
    let cfg = Config::load()?;
    cfg.ensure_state_dir()?;
    crate::logging::init_file_log(&cfg.runtime_dir().join("export.log"));
    cfg.require_collector()?;
    anyhow::ensure!(
        !retry_raw_quarantine || cfg.sync_raw_values,
        "--retry-raw-quarantine requires encrypted raw synchronization to be enabled"
    );
    anyhow::ensure!(
        identity_fd.is_none() || serve_queries,
        "--identity-fd requires --watch --serve-queries"
    );
    #[cfg(unix)]
    let raw_identities = claimed_identity_file
        .map(load_identities_from_claimed_file)
        .transpose()?
        .map(std::sync::Arc::new);
    #[cfg(not(unix))]
    let raw_identities: Option<std::sync::Arc<gently_raw::ReaderIdentities>> = {
        let _ = identity_fd;
        None
    };

    let lock_path = cfg.runtime_dir().join("export.lock");
    let lock = gently_store::private_fs::open_private_file(&lock_path, false)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    match lock.try_lock_exclusive() {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            if watch_interval.is_some() {
                anyhow::bail!("another exporter is already running");
            }
            tracing::debug!("another exporter holds the lock; exiting");
            return Ok(());
        }
        Err(e) => return Err(e).context("acquiring export lock"),
    }
    let store = Store::open(&cfg.state_db())?;
    if retry_raw_quarantine {
        let objects = store.raw_objects_retry_quarantined(&cfg.tenant_id)?;
        tracing::info!(objects, "retained rejected ciphertext scheduled for retry");
    }
    #[cfg(unix)]
    let broker = if serve_queries {
        Some(crate::query_broker::QueryBroker::bind(&cfg)?)
    } else {
        None
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?;

    // Construct QUIC inside the runtime because reqwest spawns its driver.
    // The daemon keeps these clients and their connections for its lifetime.
    let result = runtime.block_on(async {
        let http2 = Http2Transport::new(
            &cfg.collector_url,
            &cfg.token,
            &cfg.tenant_id,
            cfg.export_timeout_secs,
        )?;
        let quic = if cfg.prefer_quic {
            match QuicTransport::new(
                &cfg.collector_url,
                &cfg.token,
                &cfg.tenant_id,
                cfg.export_timeout_secs,
            ) {
                Ok(q) => Some(q),
                Err(e) => {
                    tracing::warn!(error = %e, "QUIC client unavailable; using HTTP/2");
                    None
                }
            }
        } else {
            None
        };
        let transport = PreferQuic::new(quic, http2);
        let raw_sync = if cfg.sync_raw_values {
            Some(RawSync {
                client: crate::collector::CollectorClient::new(
                    &cfg.collector_url,
                    &cfg.token,
                    &cfg.tenant_id,
                    cfg.export_timeout_secs,
                )
                .map_err(|_| {
                    ExportError::Unavailable("building ciphertext client failed".into())
                })?,
                tenant_id: cfg.tenant_id.clone(),
            })
        } else {
            None
        };
        if let Some(interval) = watch_interval {
            tracing::info!(?interval, "export watcher started");
            let watch = watch_loop(
                &store,
                &transport,
                cfg.export_batch,
                raw_sync.as_ref(),
                interval,
                wait_for_shutdown_signal(),
            );
            #[cfg(unix)]
            if let Some(broker) = broker {
                return tokio::select! {
                    result = watch => result,
                    result = broker.serve(&cfg, raw_identities) => {
                        Err(ExportError::Unavailable(result.err()
                            .map(|e| e.to_string()).unwrap_or_else(|| "query broker stopped".into())))
                    }
                };
            }
            watch.await
        } else {
            export_with_retry(
                &store,
                &transport,
                cfg.export_batch,
                raw_sync.as_ref(),
            )
            .await
        }
    });
    let _ = FileExt::unlock(&lock);

    match &result {
        Ok(n) => {
            if watch_interval.is_some() {
                tracing::info!("export watcher stopped");
            } else {
                tracing::info!(delivered = n, "export drain complete");
                let _ = store.health_record_success(now_nanos());
            }
            Ok(())
        }
        Err(e) => {
            let _ = store.health_record_failure(now_nanos(), &e.to_string());
            Err(anyhow::anyhow!("{e}")).context("export drain")
        }
    }
}

async fn export_with_retry<T: Transport>(
    store: &Store,
    transport: &T,
    batch_size: usize,
    raw_sync: Option<&RawSync>,
) -> Result<usize, ExportError> {
    for attempt in 0..MAX_ATTEMPTS {
        match drain_all(store, transport, batch_size, raw_sync).await {
            Ok(outcome) => return Ok(outcome.spans),
            Err(e) => {
                if !e.retryable() || attempt + 1 == MAX_ATTEMPTS {
                    return Err(e);
                }
                let backoff = BACKOFF_BASE * 2u32.pow(attempt);
                tracing::warn!(error = %e, attempt = attempt + 1, ?backoff, "export retry");
                tokio::time::sleep(backoff).await;
            }
        }
    }
    unreachable!("retry budget is nonzero")
}

async fn watch_loop<T: Transport, F: Future<Output = std::io::Result<()>>>(
    store: &Store,
    transport: &T,
    batch_size: usize,
    raw_sync: Option<&RawSync>,
    interval: Duration,
    shutdown: F,
) -> Result<usize, ExportError> {
    tokio::pin!(shutdown);
    let mut failures = 0u32;
    let mut delivered_total = 0usize;
    loop {
        let mut delay = interval;
        if store.outbox_len()? > 0
            || raw_sync.is_some_and(|raw| {
                store
                    .raw_objects_pending(&raw.tenant_id, 1)
                    .map(|objects| !objects.is_empty())
                    .unwrap_or(true)
            })
        {
            let result = tokio::select! {
                stopped = &mut shutdown => {
                    stopped.map_err(|e| ExportError::Unavailable(format!("waiting for Ctrl-C: {e}")))?;
                    return Ok(delivered_total);
                }
                result = drain_all(store, transport, batch_size, raw_sync) => result,
            };
            match result {
                Ok(outcome) => {
                    delivered_total += outcome.spans;
                    failures = 0;
                    if outcome.spans > 0 || outcome.raw_objects > 0 {
                        let _ = store.health_record_success(now_nanos());
                        tracing::info!(
                            spans = outcome.spans,
                            raw_objects = outcome.raw_objects,
                            "export watcher delivered queued telemetry"
                        );
                    }
                }
                Err(e) => {
                    let _ = store.health_record_failure(now_nanos(), &e.to_string());
                    if !e.retryable() {
                        return Err(e);
                    }
                    delay = (BACKOFF_BASE * 2u32.pow(failures.min(7))).min(WATCH_MAX_BACKOFF);
                    failures = failures.saturating_add(1);
                    tracing::warn!(error = %e, ?delay, "export watcher unavailable; rows remain queued");
                }
            }
        }
        tokio::select! {
            stopped = &mut shutdown => {
                stopped.map_err(|e| ExportError::Unavailable(format!("waiting for Ctrl-C: {e}")))?;
                return Ok(delivered_total);
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

async fn wait_for_shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => res,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[cfg(unix)]
pub(crate) fn claim_identity_fd(fd: i32) -> Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    anyhow::ensure!(
        fd >= 3,
        "inherited reader identity descriptor must be private"
    );
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    anyhow::ensure!(
        flags >= 0,
        "inherited reader identity descriptor is invalid"
    );
    let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    anyhow::ensure!(
        unsafe { libc::fstat(fd, &mut stat) } == 0,
        "cannot inspect inherited reader identity descriptor"
    );
    let mode = stat.st_mode & libc::S_IFMT;
    let owner_only = (stat.st_mode & 0o077) == 0;
    let is_valid_reg = mode == libc::S_IFREG && stat.st_nlink == 1 && owner_only;
    // Anonymous pipes (`pipe(2)`) have st_nlink == 0 and st_mode 0o660 on macOS;
    // named FIFOs (st_nlink >= 1) must be owner-only.
    let is_valid_fifo = mode == libc::S_IFIFO && (stat.st_nlink == 0 || owner_only);
    anyhow::ensure!(
        (is_valid_reg || is_valid_fifo) && stat.st_uid == unsafe { libc::geteuid() },
        "inherited reader identity descriptor must be an owner-only file or pipe"
    );
    // Take ownership directly before logging/config opens new descriptors so fd
    // cannot collide and is closed cleanly right after reading.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn load_identities_from_claimed_file(file: std::fs::File) -> Result<gently_raw::ReaderIdentities> {
    gently_raw::load_identities_from_reader(file)
        .map_err(|_| anyhow::anyhow!("cannot unlock inherited reader identity"))
}

struct RawSync {
    client: crate::collector::CollectorClient,
    tenant_id: String,
}

struct DrainOutcome {
    spans: usize,
    raw_objects: usize,
}

async fn drain_all<T: Transport>(
    store: &Store,
    transport: &T,
    batch_size: usize,
    raw_sync: Option<&RawSync>,
) -> Result<DrainOutcome, ExportError> {
    let raw_objects = if let Some(raw) = raw_sync {
        sync_ciphertext(store, &raw.client, &raw.tenant_id).await?
    } else {
        0
    };
    let spans = drain(store, transport, batch_size).await?;
    Ok(DrainOutcome { spans, raw_objects })
}

async fn sync_ciphertext(
    store: &Store,
    client: &crate::collector::CollectorClient,
    tenant: &str,
) -> Result<usize, ExportError> {
    let mut delivered = 0;
    loop {
        let pending = store.raw_objects_pending(tenant, 16)?;
        if pending.is_empty() {
            return Ok(delivered);
        }
        for object in pending {
            match client.upload_raw(&object).await {
                Ok(()) => {
                    store.raw_objects_mark_synced(tenant, &[object.context.raw_ref])?;
                    delivered += 1;
                }
                Err(ExportError::Rejected(status)) => {
                    store.raw_object_quarantine(tenant, &object.context.raw_ref, status)?;
                    tracing::warn!(status, "collector rejected ciphertext; retained in raw quarantine; metadata export continues");
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gently_core::{OtlpRequest, Resource};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn raw_fixture(store: &Store) -> gently_raw::RawObject {
        use gently_raw::*;
        use std::collections::BTreeMap;
        let identity = gently_raw::generate_device_identity();
        let owner = OwnerKey::generate();
        let manifest = Manifest {
            version: 1,
            tenant_id: "tenant-a".into(),
            key_epoch: 1,
            expires_unix_secs: 4_102_444_800,
            readers: vec![Recipient {
                device_id: "reader".into(),
                key_id: "reader-key".into(),
                recipient: identity.to_public().to_string(),
            }],
        };
        let signed = sign_manifest(manifest, &owner).unwrap();
        let pin = TrustPin {
            tenant_id: "tenant-a".into(),
            owner_verify_key_b64: owner.verification_key_b64(),
            min_epoch: 1,
            manifest_digest: manifest_digest(&signed.manifest).unwrap(),
        };
        let verified = VerifiedManifest::verify(&signed, &pin).unwrap();
        let context = RawContext {
            tenant_id: "tenant-a".into(),
            device_id: "capture-host".into(),
            key_epoch: 1,
            raw_ref: new_raw_ref(),
            session_id: "session".into(),
            harness: "codex".into(),
            event: "UserPromptSubmit".into(),
        };
        let object = seal(
            &verified,
            context,
            BTreeMap::from([("gently.prompt".into(), "synthetic-raw-canary".into())]),
            BTreeMap::from([("gently.prompt".into(), vec!["span".into()])]),
        )
        .unwrap();
        store.raw_object_put(&object).unwrap();
        object
    }

    #[tokio::test]
    async fn ciphertext_sync_needs_no_reader_key_and_acknowledges_only_success() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let object = raw_fixture(&store);
        let (base, server) = crate::collector::tests::server("200 OK", "{}");
        let client =
            crate::collector::CollectorClient::new(&base, "synthetic-auth", "tenant-a", 2).unwrap();
        assert_eq!(
            sync_ciphertext(&store, &client, "tenant-a").await.unwrap(),
            1
        );
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/raw-values?tenant_id=tenant-a "));
        assert!(request.contains(&object.ciphertext_b64));
        assert!(!request.contains("synthetic-raw-canary"));
        assert!(store
            .raw_objects_pending("tenant-a", 16)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn watch_uploads_ciphertext_when_metadata_outbox_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        store
            .health_record_failure(1, "synthetic previous outage")
            .unwrap();
        raw_fixture(&store);
        let (base, server) = crate::collector::tests::server("200 OK", "{}");
        let raw = RawSync {
            client: crate::collector::CollectorClient::new(&base, "synthetic-auth", "tenant-a", 2)
                .unwrap(),
            tenant_id: "tenant-a".into(),
        };
        let transport = recorder(false, false);
        let shutdown = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        };
        assert_eq!(
            watch_loop(
                &store,
                &transport,
                10,
                Some(&raw),
                Duration::from_millis(5),
                shutdown
            )
            .await
            .unwrap(),
            0
        );
        server.join().unwrap();
        assert!(store.raw_objects_pending("tenant-a", 1).unwrap().is_empty());
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
        let health = store.health_snapshot().unwrap();
        assert!(health.last_ok_unix_nano.is_some());
        assert_eq!(health.consecutive_failures, 0);
        assert_eq!(health.last_error, None);
    }

    #[tokio::test]
    async fn rejected_ciphertext_does_not_block_metadata_and_can_be_retried() {
        let (_directory, store) = fixture();
        let object = raw_fixture(&store);
        let (base, rejected_server) =
            crate::collector::tests::server("409 Conflict", "synthetic-sensitive-response");
        let raw = RawSync {
            client: crate::collector::CollectorClient::new(&base, "synthetic-auth", "tenant-a", 2)
                .unwrap(),
            tenant_id: "tenant-a".into(),
        };
        let transport = recorder(false, false);
        drain_all(&store, &transport, 10, Some(&raw)).await.unwrap();
        rejected_server.join().unwrap();
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.outbox_len().unwrap(), 0);
        assert!(store
            .raw_objects_pending("tenant-a", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .raw_object_get("tenant-a", &object.context.raw_ref)
                .unwrap(),
            Some(object)
        );
        assert_eq!(store.raw_objects_retry_quarantined("tenant-a").unwrap(), 1);
        let (base, successful_server) = crate::collector::tests::server("200 OK", "{}");
        let client =
            crate::collector::CollectorClient::new(&base, "synthetic-auth", "tenant-a", 2).unwrap();
        assert_eq!(
            sync_ciphertext(&store, &client, "tenant-a").await.unwrap(),
            1
        );
        successful_server.join().unwrap();
        assert!(store
            .raw_objects_pending("tenant-a", 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn rejected_ciphertext_authentication_preserves_pending_object() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        raw_fixture(&store);
        let (base, server) =
            crate::collector::tests::server("403 Forbidden", "synthetic-secret-never-forward");
        let client =
            crate::collector::CollectorClient::new(&base, "synthetic-auth", "tenant-a", 2).unwrap();
        assert!(matches!(
            sync_ciphertext(&store, &client, "tenant-a").await,
            Err(ExportError::Authentication(403))
        ));
        server.join().unwrap();
        assert_eq!(store.raw_objects_pending("tenant-a", 16).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_large_backlog_survives_authentication_failure() {
        // Above the 10,000-envelope cap earlier versions could trim to.
        const BACKLOG: usize = 10_001;
        let (_directory, store) = fixture();
        for _ in 0..BACKLOG - 1 {
            enqueue(&store);
        }
        let transport = recorder(true, false);
        assert!(matches!(
            export_with_retry(&store, &transport, 100, None).await,
            Err(ExportError::Authentication(401))
        ));
        assert_eq!(store.outbox_len().unwrap(), BACKLOG);
        assert_eq!(store.quarantine_len().unwrap(), 0);
    }

    struct Recorder {
        calls: AtomicUsize,
        auth_failure: bool,
        unavailable: bool,
    }
    impl Transport for Recorder {
        async fn send(&self, _body: Vec<u8>) -> Result<(), ExportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.auth_failure {
                Err(ExportError::Authentication(401))
            } else if self.unavailable {
                Err(ExportError::Unavailable("synthetic unavailable".into()))
            } else {
                Ok(())
            }
        }
    }
    fn fixture() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("state.db")).unwrap();
        enqueue(&store);
        (directory, store)
    }
    fn enqueue(store: &Store) {
        let request =
            OtlpRequest::single(&Resource::new("synthetic", "codex", "/synthetic"), vec![]);
        store
            .outbox_enqueue(&serde_json::to_string(&request).unwrap())
            .unwrap();
    }
    fn recorder(auth_failure: bool, unavailable: bool) -> Recorder {
        Recorder {
            calls: AtomicUsize::new(0),
            auth_failure,
            unavailable,
        }
    }

    #[tokio::test]
    async fn one_shot_authentication_failure_is_not_retried() {
        let (_directory, store) = fixture();
        let transport = recorder(true, false);
        assert!(matches!(
            export_with_retry(&store, &transport, 100, None).await,
            Err(ExportError::Authentication(401))
        ));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.outbox_len().unwrap(), 1);
        assert_eq!(store.quarantine_len().unwrap(), 0);
    }

    #[tokio::test]
    async fn retry_budget_has_no_sleep_after_final_failure() {
        let (_directory, store) = fixture();
        let transport = recorder(false, true);
        let started = std::time::Instant::now();
        assert!(export_with_retry(&store, &transport, 100, None)
            .await
            .is_err());
        assert_eq!(transport.calls.load(Ordering::SeqCst), 3);
        assert_eq!(store.outbox_len().unwrap(), 1);
        // Two sleeps total 750ms; the old final sleep made this 1750ms.
        assert!(started.elapsed() < Duration::from_millis(1600));
    }

    #[tokio::test]
    async fn watch_drains_backlog_and_later_rows_then_stops_cleanly() {
        let (_directory, store) = fixture();
        let transport = recorder(false, false);
        let shutdown = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            enqueue(&store);
            tokio::time::sleep(Duration::from_millis(40)).await;
            Ok(())
        };
        watch_loop(
            &store,
            &transport,
            100,
            None,
            Duration::from_millis(5),
            shutdown,
        )
        .await
        .unwrap();
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
        assert_eq!(store.outbox_len().unwrap(), 0);
    }

    struct PendingSend {
        calls: AtomicUsize,
    }
    impl Transport for PendingSend {
        async fn send(&self, _body: Vec<u8>) -> Result<(), ExportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn watcher_shutdown_during_send_preserves_pending_rows() {
        let (_directory, store) = fixture();
        let transport = PendingSend {
            calls: AtomicUsize::new(0),
        };
        let shutdown = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(())
        };
        assert_eq!(
            watch_loop(
                &store,
                &transport,
                100,
                None,
                Duration::from_millis(5),
                shutdown
            )
            .await
            .unwrap(),
            0
        );
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.outbox_len().unwrap(), 1);
        assert_eq!(store.quarantine_len().unwrap(), 0);
    }

    #[tokio::test]
    async fn watch_stops_on_authentication_failure_and_keeps_rows() {
        let (_directory, store) = fixture();
        let transport = recorder(true, false);
        assert!(matches!(
            watch_loop(
                &store,
                &transport,
                100,
                None,
                Duration::from_millis(5),
                std::future::pending()
            )
            .await,
            Err(ExportError::Authentication(401))
        ));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.outbox_len().unwrap(), 1);
        assert_eq!(store.quarantine_len().unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn claim_identity_fd_requires_owner_only_mode_and_allows_pipes() {
        use std::os::fd::IntoRawFd;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("id.key");
        std::fs::write(&path, "AGE-SECRET-KEY-TEST\n").unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let fd_bad = std::fs::File::open(&path).unwrap().into_raw_fd();
        let fd_bad_high = unsafe { libc::fcntl(fd_bad, libc::F_DUPFD_CLOEXEC, 3) };
        unsafe { libc::close(fd_bad) };
        assert!(claim_identity_fd(fd_bad_high).is_err());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let fd_ok = std::fs::File::open(&path).unwrap().into_raw_fd();
        let fd_ok_high = unsafe { libc::fcntl(fd_ok, libc::F_DUPFD_CLOEXEC, 3) };
        unsafe { libc::close(fd_ok) };
        assert!(claim_identity_fd(fd_ok_high).is_ok());

        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_high = unsafe { libc::fcntl(fds[0], libc::F_DUPFD_CLOEXEC, 3) };
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        assert!(claim_identity_fd(read_high).is_ok());
    }
}
