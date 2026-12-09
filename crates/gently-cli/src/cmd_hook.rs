//! `gently hook` - the harness hook entrypoint.
//!
//! Hard contract: this command writes **nothing** to stdout (Claude Code parses
//! hook stdout as JSON control output; a stray byte corrupts the live session)
//! and **always exits 0** (a non-zero exit can break the user's session). All
//! diagnostics go to `<state_dir>/hook.log`. This is the one deliberate
//! exception to the repo's let-it-crash rule: internally we still fail fast and
//! log, but never surface a fault that could disrupt the harness.

use crate::config::Config;
use crate::local_raw::{self, PolicyState};
use crate::HarnessKind;
use gently_core::{OtlpRequest, Resource, Span, SpanId, SpanKind, Status, TraceId};
use gently_harness::{apply, Antigravity, ClaudeCode, Codex, Harness, Parsed, SpanOp};
use gently_store::{CaptureOutcome, Store, StoreError};
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

/// Run the hook. Never returns an error to the caller; never touches stdout.
pub fn run(harness: HarnessKind) {
    // Catch every panic so a bug in our span logic cannot ever break the
    // harness session. The result is logged and discarded; exit stays 0.
    let _ = std::panic::catch_unwind(|| {
        if process(harness, false).is_err() {
            // Parsing/encryption errors may incorporate attacker-controlled
            // input. Only a fixed diagnostic can reach a persistent log.
            tracing::error!("hook processing failed; check configuration and recipient policy");
        }
    });
}

/// Strict stdin ingest for trusted local supervisors. Unlike the harness hook
/// compatibility route, capture reports errors to its caller and requires an
/// encrypted raw object to commit with the corresponding event.
pub fn capture(harness: HarnessKind, json_receipt: bool) -> anyhow::Result<()> {
    let receipt = process(harness, true)?;
    if json_receipt {
        let receipt = receipt.expect("strict capture returns its committed receipt");
        println!("{}", serde_json::to_string(&receipt)?);
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct CaptureReceipt {
    version: u8,
    captured: bool,
    session_id: String,
    trace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_id: Option<String>,
    raw_refs: Vec<String>,
}

const MAX_CAPTURE_ENVELOPE_BYTES: u64 = 8 * 1024 * 1024;

fn process(harness: HarnessKind, strict_capture: bool) -> anyhow::Result<Option<CaptureReceipt>> {
    let cfg = Config::load()?;
    cfg.ensure_state_dir()?;
    crate::logging::init_file_log(&cfg.runtime_dir().join("hook.log"));
    let store = Store::open(&cfg.state_db())?;

    let mut raw = String::new();
    if let Err(error) = std::io::stdin()
        .take(MAX_CAPTURE_ENVELOPE_BYTES + 1)
        .read_to_string(&mut raw)
    {
        if strict_capture {
            let _ = store.capture_record(CaptureOutcome::CaptureFailed, now_nanos());
        }
        return Err(error.into());
    }
    if strict_capture && raw.len() as u64 > MAX_CAPTURE_ENVELOPE_BYTES {
        store.capture_record(CaptureOutcome::Oversized, now_nanos())?;
        anyhow::bail!("capture envelope exceeds the 8 MiB limit");
    }
    let value = match crate::json_fidelity::parse(&raw) {
        Ok(value) => value,
        Err(error) => {
            let _ = store.capture_record(CaptureOutcome::InvalidHook, now_nanos());
            return Err(error);
        }
    };
    if strict_capture {
        anyhow::ensure!(
            value.get("workspace_id").and_then(|v| v.as_str()) == Some(cfg.tenant_id.as_str()),
            "capture envelope workspace does not match this telemetry spool"
        );
        anyhow::ensure!(
            value.get("role").and_then(|v| v.as_str()) == Some(cfg.device_id.as_str()),
            "capture envelope role does not match this telemetry spool"
        );
    }

    let adapter: &dyn Harness = match harness {
        HarnessKind::Claude => &ClaudeCode,
        HarnessKind::Codex => &Codex,
        HarnessKind::Antigravity => &Antigravity,
    };
    let mut parsed = match adapter.parse(&value) {
        Ok(parsed) => parsed,
        Err(error) => {
            let _ = store.capture_record(CaptureOutcome::InvalidHook, now_nanos());
            return Err(error.into());
        }
    };
    let mut metadata_parsed = parsed.clone();
    local_raw::metadata_only(&mut metadata_parsed);
    let mut outcome = CaptureOutcome::MetadataOnly;
    let prepared_raw = match local_raw::prepare(&cfg, &value, &mut parsed, adapter.name()) {
        Ok(prepared) => {
            if prepared.is_some() {
                outcome = CaptureOutcome::Encrypted;
            }
            prepared
        }
        Err(_) => {
            outcome = if matches!(local_raw::policy_health(&cfg), PolicyState::Expired(_)) {
                CaptureOutcome::PolicyExpired
            } else {
                CaptureOutcome::PolicyUnavailable
            };
            tracing::warn!("encrypted raw capture unavailable; preserving length-only telemetry");
            None
        }
    };
    if strict_capture && prepared_raw.is_none() {
        store.capture_record(outcome, now_nanos())?;
        anyhow::bail!("capture requires enabled, trusted encrypted raw policy");
    }
    // `tmux_pane` is filled from `$TMUX_PANE` inside `Resource::new`; the
    // transcript path rides in from the payload so a pane→session query also
    // yields the exact session file.
    let resource = Resource::new(&parsed.session_id, adapter.name(), &parsed.cwd)
        .with_transcript_path(parsed.transcript_path.as_deref().unwrap_or_default());

    let capturing = prepared_raw.is_some();
    let raw_ref = prepared_raw.as_ref().map(|raw| raw.reference().to_owned());
    let result = store.transaction::<_, anyhow::Error>(|store| {
        let resolved_turn_id =
            enqueue_event(store, &cfg, &parsed, &value, &resource, prepared_raw)?;
        store.capture_record(outcome, now_nanos())?;
        Ok(resolved_turn_id)
    });
    let resolved_turn_id = match result {
        Ok(turn_id) => turn_id,
        Err(error) => {
            if !capturing {
                let _ = store.capture_record(CaptureOutcome::CaptureFailed, now_nanos());
                return Err(error);
            }
            outcome = fallback_outcome(&error, local_raw::policy_health(&cfg));
            // The ciphertext transaction has rolled back every lifecycle write and
            // ref. An oversized payload or expired policy must not lose telemetry.
            tracing::warn!("encrypted raw capture unavailable; preserving length-only telemetry");
            let fallback = store.transaction::<_, anyhow::Error>(|store| {
                let turn_id =
                    enqueue_event(store, &cfg, &metadata_parsed, &value, &resource, None)?;
                store.capture_record(outcome, now_nanos())?;
                Ok(turn_id)
            });
            let turn_id = match fallback {
                Ok(turn_id) => turn_id,
                Err(error) => {
                    let _ = store.capture_record(CaptureOutcome::CaptureFailed, now_nanos());
                    return Err(error);
                }
            };
            if strict_capture {
                anyhow::bail!("encrypted capture could not be committed");
            }
            turn_id
        }
    };
    let receipt = if strict_capture {
        Some(CaptureReceipt {
            version: 1,
            captured: true,
            session_id: parsed.session_id.clone(),
            trace_id: gently_core::TraceId::from_session(&parsed.session_id).to_hex(),
            turn_id: resolved_turn_id,
            raw_refs: vec![raw_ref.expect("strict capture requires encrypted raw")],
        })
    } else {
        None
    };

    // Provisional spans whose close never arrives stay in `open_spans`: one
    // small row each, so a close that arrives days later still has its start.

    // Terminal events flush unconditionally so the last spans always ship;
    // other events throttle (skip the spawn if an exporter is already running).
    maybe_spawn_export(&cfg, is_terminal_event(harness, &parsed.event_name));
    Ok(receipt)
}

/// Classify a failed encrypted transaction. First match wins. The label commits
/// with the metadata fallback, so each one means metadata was kept and only the
/// ciphertext was dropped; if the fallback fails too, `CaptureFailed` is
/// recorded instead.
fn fallback_outcome(error: &anyhow::Error, policy: PolicyState) -> CaptureOutcome {
    match (
        error.downcast_ref::<StoreError>(),
        error.downcast_ref::<gently_raw::Error>(),
        policy,
    ) {
        (Some(StoreError::RawCapacity), _, _) => CaptureOutcome::RawCapacity,
        (Some(_), _, _) => CaptureOutcome::RawStoreFailed,
        (_, Some(gently_raw::Error::Oversized(_)), _) => CaptureOutcome::Oversized,
        (_, _, PolicyState::Expired(_)) => CaptureOutcome::PolicyExpired,
        (_, Some(_), _) => CaptureOutcome::SealFailed,
        (None, None, _) => CaptureOutcome::RawStoreFailed,
    }
}

fn enqueue_event(
    store: &Store,
    cfg: &Config,
    parsed: &Parsed,
    value: &serde_json::Value,
    resource: &Resource,
    prepared_raw: Option<local_raw::PreparedRaw>,
) -> anyhow::Result<Option<String>> {
    let now = now_nanos();
    let (spans, resolved_turn_id) = if is_point_event(parsed) {
        // The modelled span is itself the instant record, so it carries the
        // payload length/ref a separate `hook:` receipt would have held.
        let folded = fold_payload_attrs(parsed, value, prepared_raw.as_ref())?;
        let spans = apply(store, &folded, now)?;
        let turn_id = resolved_turn_id(parsed, &spans);
        (spans, turn_id)
    } else {
        let mut spans = apply(store, parsed, now)?;
        let turn_id = resolved_turn_id(parsed, &spans);
        let mut receipt = hook_receipt(parsed, value, now, turn_id.as_deref())?;
        if let Some(raw) = &prepared_raw {
            receipt
                .attributes
                .push(("gently.hook_payload.raw_ref".into(), raw.reference().into()));
        }
        spans.push(receipt);
        (spans, turn_id)
    };
    if let Some(prepared_raw) = prepared_raw {
        let objects = prepared_raw.seal_for_spans(store, &spans)?;
        if objects.len() == 1 {
            store.raw_object_put(&objects[0])?;
        } else {
            let (manifest, chunks) = objects.split_last().expect("chunked seal has manifest");
            store.raw_object_put_chunked(chunks, manifest)?;
        }
    }
    // One durable envelope per hook commits with ciphertext and lifecycle state.
    if !spans.is_empty() {
        let mut req = OtlpRequest::single(resource, spans);
        for (key, value) in [
            ("gently.tenant_id", &cfg.tenant_id),
            ("gently.device_id", &cfg.device_id),
        ] {
            req.resource_spans[0]
                .resource
                .attributes
                .push(gently_core::otlp::KeyValue {
                    key: key.into(),
                    value: gently_core::otlp::AnyValue {
                        string_value: Some(value.clone()),
                        int_value: None,
                    },
                });
        }
        store.outbox_enqueue(&serde_json::to_string(&req)?)?;
    }
    Ok(resolved_turn_id)
}

fn resolved_turn_id(parsed: &Parsed, spans: &[Span]) -> Option<String> {
    parsed.turn_id.clone().or_else(|| {
        spans.iter().find_map(|span| {
            span.attributes
                .iter()
                .find(|(key, _)| key == "gently.turn_id")
                .map(|(_, value)| value.clone())
        })
    })
}

/// True when every op is an instant marker: its span is already the whole
/// observation, so a `hook:` receipt would duplicate it. Lifecycle ops (tool,
/// turn, session, agent) update aggregates whose attrs a later event replaces,
/// so those keep their receipt.
fn is_point_event(parsed: &Parsed) -> bool {
    !parsed.ops.is_empty()
        && parsed
            .ops
            .iter()
            .all(|op| matches!(op, SpanOp::Mark { .. } | SpanOp::MarkContext { .. }))
}

/// Receipt-only attrs, moved onto the point spans themselves.
fn fold_payload_attrs(
    parsed: &Parsed,
    value: &serde_json::Value,
    raw: Option<&local_raw::PreparedRaw>,
) -> anyhow::Result<Parsed> {
    let bytes = serde_json::to_vec(value)?.len().to_string();
    let mut folded = parsed.clone();
    for op in &mut folded.ops {
        let (SpanOp::Mark { attrs, .. } | SpanOp::MarkContext { attrs, .. }) = op else {
            continue;
        };
        attrs.push(("gently.hook_payload.bytes".into(), bytes.clone()));
        if let Some(raw) = raw {
            attrs.push(("gently.hook_payload.raw_ref".into(), raw.reference().into()));
        }
    }
    Ok(folded)
}

fn hook_receipt(
    parsed: &Parsed,
    value: &serde_json::Value,
    now: u64,
    turn_id: Option<&str>,
) -> anyhow::Result<Span> {
    let bytes = serde_json::to_vec(value)?;
    let event = parsed.event_name.as_str();
    let mut attrs = vec![
        ("gently.event".into(), event.into()),
        ("gently.hook_payload.bytes".into(), bytes.len().to_string()),
    ];
    for key in [
        "tool_name",
        "tool_use_id",
        "turn_id",
        "prompt_id",
        "agent_id",
    ] {
        if let Some(v) = value.get(key).and_then(serde_json::Value::as_str) {
            attrs.push((format!("gently.hook.{key}"), v.into()));
        }
    }
    // Retain queryable event metadata even when a later lifecycle update
    // replaces the aggregate's attrs (for example, resume cache estimates).
    // Correlation keys stay namespaced so receipts never enter tool rollups.
    for op in &parsed.ops {
        if let SpanOp::OpenTool {
            tool_use_id: Some(id),
            ..
        }
        | SpanOp::CloseTool {
            tool_use_id: Some(id),
            ..
        } = op
        {
            if !id.is_empty() && !attrs.iter().any(|(existing, _)| existing == "gently.hook.tool_use_id") {
                attrs.push(("gently.hook.tool_use_id".into(), id.clone()));
            }
        }
        for (key, value) in op.observation_attrs() {
            let key = match key.as_str() {
                "gently.tool_name" | "gently.tool_use_id" | "gently.turn_id"
                | "gently.prompt_id" | "gently.agent_id" => {
                    key.replacen("gently.", "gently.hook.", 1)
                }
                _ => key.clone(),
            };
            if !attrs.iter().any(|(existing, _)| existing == &key) {
                attrs.push((key, value.clone()));
            }
        }
    }
    if let Some(tid) = turn_id {
        attrs.push(("gently.turn_id".into(), tid.into()));
    }
    let parent_key = parsed
        .agent_id
        .as_ref()
        .map(|id| format!("agent:{id}"))
        .unwrap_or_else(|| "session".into());
    Ok(Span {
        trace_id: TraceId::from_session(&parsed.session_id),
        span_id: SpanId::derive(
            &parsed.session_id,
            &format!("hook:{now}:{}", std::process::id()),
        ),
        parent_span_id: Some(SpanId::derive(&parsed.session_id, &parent_key)),
        name: format!("hook:{event}"),
        kind: SpanKind::Internal,
        start_unix_nano: now,
        end_unix_nano: now,
        status: Status::Unset,
        attributes: attrs,
    })
}

/// Terminal events flush the exporter unconditionally so the last spans always
/// ship. Codex interrupts close a turn without claiming success or failure.
fn is_terminal_event(harness: HarnessKind, event: &str) -> bool {
    match harness {
        HarnessKind::Claude => matches!(event, "Stop" | "StopFailure" | "SessionEnd"),
        HarnessKind::Codex => matches!(event, "Stop" | "Interrupt" | "SessionEnd"),
        HarnessKind::Antigravity => matches!(event, "Stop"),
    }
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// Spawn the detached exporter, unless throttled.
///
/// Hot-path guard: the exporter is a separate process, so spawning one on every
/// hook would fork+exec on every tool call (and under parallel tools, many at
/// once). When `force` is false we first probe the exporter lock - if an
/// exporter already holds it, we skip the spawn entirely, because that running
/// exporter drains in a loop until the outbox is empty and will pick up the row
/// we just enqueued. `force` (terminal events) always spawns so the final flush
/// is guaranteed even if the previous exporter had already moved past our row.
fn maybe_spawn_export(cfg: &Config, force: bool) {
    // Desktop hooks often have no token. They queue for the persistent watcher
    // without repeated failed exporter processes or biometric prompts.
    if cfg.token.is_empty() || cfg.collector_url.is_empty() {
        return;
    }
    if !force && exporter_running(cfg) {
        return;
    }
    spawn_detached_export();
}

/// Non-blocking probe: is an exporter currently holding the lock? Acquiring then
/// immediately releasing is a cheap local file op; a held lock means "running".
fn exporter_running(cfg: &Config) -> bool {
    use fs4::fs_std::FileExt;
    let Ok(file) =
        gently_store::private_fs::open_private_file(&cfg.runtime_dir().join("export.lock"), false)
    else {
        return false; // can't tell → don't suppress the spawn
    };
    match file.try_lock_exclusive() {
        Ok(()) => {
            let _ = FileExt::unlock(&file);
            false
        }
        Err(_) => true, // held by a running exporter
    }
}

/// Launch `gently export` fully detached so the hook never blocks on the
/// network. A new process group keeps it clear of the shell's job-control
/// signals; the child reparents to init when this process exits.
fn spawn_detached_export() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = std::process::Command::new(exe);
    // This build preserves history by default, but `exe` names a path that a
    // reinstall can repoint at an older version before the child starts, and
    // those versions trim queued history unless this flag is passed.
    cmd.arg("export")
        .env_remove("GENTLY_READ_TOKEN")
        .arg("--preserve-backlog")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    // Spawn and forget: do not wait. A failed spawn is non-fatal - the next
    // hook will try again and the outbox is durable.
    let _ = cmd.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_outcome_priority_is_store_then_size_then_policy_then_sealing() {
        let expired = PolicyState::Expired(1);
        let valid = PolicyState::Valid(u64::MAX);
        let store = |e: StoreError| anyhow::Error::from(e);
        let raw = |e: gently_raw::Error| anyhow::Error::from(e);
        let cases = [
            (
                store(StoreError::RawCapacity),
                expired,
                CaptureOutcome::RawCapacity,
            ),
            (
                store(StoreError::RawCapacity).context("synthetic context"),
                valid,
                CaptureOutcome::RawCapacity,
            ),
            (
                store(StoreError::Io(std::io::Error::other("synthetic"))),
                expired,
                CaptureOutcome::RawStoreFailed,
            ),
            (
                raw(gently_raw::Error::Oversized("ciphertext")),
                expired,
                CaptureOutcome::Oversized,
            ),
            (
                raw(gently_raw::Error::Crypto("synthetic")),
                expired,
                CaptureOutcome::PolicyExpired,
            ),
            (
                raw(gently_raw::Error::Crypto("synthetic")),
                valid,
                CaptureOutcome::SealFailed,
            ),
            (
                raw(gently_raw::Error::Invalid("synthetic")),
                PolicyState::Unavailable,
                CaptureOutcome::SealFailed,
            ),
            (
                anyhow::anyhow!("synthetic"),
                expired,
                CaptureOutcome::PolicyExpired,
            ),
            (
                anyhow::anyhow!("synthetic"),
                valid,
                CaptureOutcome::RawStoreFailed,
            ),
        ];
        for (error, policy, expected) in cases {
            assert_eq!(fallback_outcome(&error, policy), expected, "{error:#}");
        }
    }
}
