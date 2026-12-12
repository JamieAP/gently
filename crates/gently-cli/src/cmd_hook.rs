//! `gently hook` - the harness hook entrypoint.
//!
//! Hard contract: this command writes **nothing** to stdout (Claude Code parses
//! hook stdout as JSON control output; a stray byte corrupts the live session)
//! and **always exits 0** (a non-zero exit can break the user's session). All
//! diagnostics go to `<state_dir>/hook.log`. This is the one deliberate
//! exception to the repo's let-it-crash rule: internally we still fail fast and
//! log, but never surface a fault that could disrupt the harness.
//!
//! The single documented exception to the silent stdout: on `SessionStart`,
//! when export has been stalled longer than `stale_export_warning_hours`, the
//! hook prints exactly one line, a JSON object `{"systemMessage": "..."}`.
//! Claude Code and Codex both show that text to the user, not the model. Any
//! failure while working it out is logged and prints nothing.

use crate::antigravity_transcript;
use crate::config::Config;
use crate::export_state::{self, ExportState};
use crate::local_raw::{self, PolicyState};
use crate::HarnessKind;
use gently_core::{OtlpRequest, Resource, Span, SpanId, SpanKind, Status, TraceId};
use gently_harness::{
    apply, Antigravity, ClaudeCode, Codex, Harness, Parsed, RequestParent, SpanOp,
};
use gently_store::{CaptureOutcome, Store, StoreError, TranscriptCursor};
use std::io::{Read, Write};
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
    if raw.len() as u64 > MAX_CAPTURE_ENVELOPE_BYTES {
        let _ = store.capture_record(CaptureOutcome::Oversized, now_nanos());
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
    let mut extra_raw_fields: std::collections::BTreeMap<String, zeroize::Zeroizing<String>> =
        std::collections::BTreeMap::new();
    if harness == HarnessKind::Antigravity {
        enrich_antigravity_agent_metadata(&value, &mut parsed);
        if cfg.capture_raw_values {
            enrich_antigravity_parsed(&store, &value, &mut parsed, &mut extra_raw_fields);
        }
    }
    let mut metadata_parsed = parsed.clone();
    local_raw::metadata_only(&mut metadata_parsed);
    let mut outcome = CaptureOutcome::MetadataOnly;
    let prepared_raw =
        match local_raw::prepare(&cfg, &value, &mut parsed, adapter.name(), extra_raw_fields) {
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
                tracing::warn!(
                    "encrypted raw capture unavailable; preserving length-only telemetry"
                );
                None
            }
        };
    if strict_capture && prepared_raw.is_none() {
        store.capture_record(outcome, now_nanos())?;
        anyhow::bail!("capture requires enabled, trusted encrypted raw policy");
    }
    // Usage read from transcripts/rollouts is queued in rows of its own; the
    // cursors advance only if all of them commit.
    let usage = match cfg.capture_usage
        && matches!(
            harness,
            HarnessKind::Claude | HarnessKind::Antigravity | HarnessKind::Codex
        ) {
        true => read_usage(&store, harness, &value, &parsed),
        false => UsageRead::default(),
    };
    // `tmux_pane` is filled from `$TMUX_PANE` inside `Resource::new`; the
    // transcript path rides in from the payload so a pane→session query also
    // yields the exact session file.
    let resource = Resource::new(&parsed.session_id, adapter.name(), &parsed.cwd)
        .with_transcript_path(parsed.transcript_path.as_deref().unwrap_or_default());

    // Usage commits on its own, before the event: a subagent's usage still
    // sees its open record before SubagentStop closes it, and a failure here
    // only leaves the cursor where it was, to be read again by a later event.
    // The event's own transaction never contains usage.
    if (!usage.cursors.is_empty() || !usage.stale_cursors.is_empty())
        && store
            .transaction::<_, anyhow::Error>(|store| {
                enqueue_usage(store, &cfg, adapter.name(), &parsed, &resource, &usage)
            })
            .is_err()
    {
        tracing::warn!("usage records could not be queued; they will be read again");
    }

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
            if strict_capture {
                let _ = store.capture_record(outcome, now_nanos());
                anyhow::bail!("encrypted capture could not be committed");
            }
            // The ciphertext transaction has rolled back every lifecycle write and
            // ref. An oversized payload or expired policy must not lose telemetry.
            tracing::warn!("encrypted raw capture unavailable; preserving length-only telemetry");
            let fallback = store.transaction::<_, anyhow::Error>(|store| {
                let turn_id =
                    enqueue_event(store, &cfg, &metadata_parsed, &value, &resource, None)?;
                store.capture_record(outcome, now_nanos())?;
                Ok(turn_id)
            });
            match fallback {
                Ok(turn_id) => turn_id,
                Err(error) => {
                    let _ = store.capture_record(CaptureOutcome::CaptureFailed, now_nanos());
                    return Err(error);
                }
            }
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
    let event = parsed.event_name.as_str();
    maybe_spawn_export(&cfg, is_terminal_event(harness, event));
    // Antigravity parses hook stdout as protojson and rejects Claude/Codex
    // `systemMessage` envelopes, so keep Antigravity hook stdout strictly empty.
    if !strict_capture && harness != HarnessKind::Antigravity {
        if let Some(line) = session_start_warning(&cfg, &store, event) {
            // A closed stdout must not turn the warning into a hook failure.
            let _ = writeln!(std::io::stdout(), "{line}");
        }
    }
    Ok(receipt)
}

/// Transcripts an event makes worth reading.
///
/// For Claude Code, turn and session ends read the main transcript (flushed
/// before `Stop`) and catch up every subagent transcript the session already
/// reads, since a subagent's last lines can land after its own stop; a
/// subagent stop reads its own.
///
/// For Antigravity, `PostInvocation` and `Stop` read the executing
/// conversation's `transcriptPath` (root or subagent), and root `Stop` also
/// catches up any subagent transcripts already being tracked for the session.
struct UsageSource {
    cursor: TranscriptCursor,
    parent: RequestParent,
    /// True when this cursor came from `store.agent_transcripts` (a previously
    /// tracked subagent caught up on root stop/end) so a deleted file prunes
    /// its stale cursor instead of retrying forever.
    tracked_catchup: bool,
}

const MAX_DISCOVERED_CLAUDE_SUBAGENTS: usize = 256;
const MAX_DISCOVERED_CLAUDE_WORKFLOWS: usize = 64;

/// Discover untracked Claude subagent transcripts beside `main_transcript`
/// (`<session>/subagents/agent-<id>.jsonl` and
/// `<session>/subagents/workflows/<run>/agent-<id>.jsonl`). Claude does not
/// fire `SubagentStop` for subagents that exit via `SubagentHandback` or
/// terminate early, so root `Stop`/`StopFailure`/`SessionEnd` catches them up.
fn discover_claude_subagents(main_transcript: &str) -> Vec<(String, String)> {
    let subagents_dir = std::path::Path::new(main_transcript)
        .with_extension("")
        .join("subagents");
    if !std::fs::symlink_metadata(&subagents_dir).is_ok_and(|m| m.file_type().is_dir()) {
        return Vec::new();
    }
    let mut found = Vec::new();
    let collect_dir = |dir: &std::path::Path, out: &mut Vec<(String, String)>| {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() >= MAX_DISCOVERED_CLAUDE_SUBAGENTS {
                break;
            }
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(agent_id) = name
                .strip_prefix("agent-")
                .and_then(|rest| rest.strip_suffix(".jsonl"))
                .filter(|id| crate::cmd_backfill::is_id(id))
            else {
                continue;
            };
            let path = entry.path();
            if let Some(path_str) = path.to_str() {
                out.push((path_str.to_owned(), agent_id.to_owned()));
            }
        }
    };
    collect_dir(&subagents_dir, &mut found);
    let workflows_dir = subagents_dir.join("workflows");
    if found.len() < MAX_DISCOVERED_CLAUDE_SUBAGENTS
        && std::fs::symlink_metadata(&workflows_dir).is_ok_and(|m| m.file_type().is_dir())
    {
        if let Ok(runs) = std::fs::read_dir(&workflows_dir) {
            for run in runs.flatten().take(MAX_DISCOVERED_CLAUDE_WORKFLOWS) {
                if found.len() >= MAX_DISCOVERED_CLAUDE_SUBAGENTS {
                    break;
                }
                if run.file_type().is_ok_and(|ft| ft.is_dir()) {
                    collect_dir(&run.path(), &mut found);
                }
            }
        }
    }
    found.sort();
    found
}

fn usage_sources(
    store: &Store,
    harness: HarnessKind,
    value: &serde_json::Value,
    parsed: &Parsed,
) -> anyhow::Result<Vec<UsageSource>> {
    let field = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|path| path.starts_with('/') && path.ends_with(".jsonl"))
            .map(str::to_owned)
    };
    let cursor = |path: String, agent_id: Option<String>| -> anyhow::Result<TranscriptCursor> {
        let mut known = store.transcript_cursor(&path)?.unwrap_or(TranscriptCursor {
            path,
            agent_id: agent_id.clone(),
            agent_type: None,
            file_id: None,
            offset: 0,
        });
        if known.agent_id.is_none() && agent_id.is_some() {
            known.agent_id = agent_id;
        }
        Ok(known)
    };
    let event = parsed.event_name.as_str();
    let mut sources = Vec::new();
    match harness {
        HarnessKind::Claude => match event {
            "Stop" | "StopFailure" | "SessionEnd" if parsed.agent_id.is_none() => {
                let mut seen = std::collections::HashSet::new();
                let main_path = field("transcript_path");
                if let Some(path) = main_path.clone() {
                    seen.insert(path.clone());
                    sources.push(UsageSource {
                        cursor: cursor(path, None)?,
                        parent: RequestParent::Context,
                        tracked_catchup: false,
                    });
                }
                for known in store.agent_transcripts(&parsed.session_id)? {
                    let agent = known.agent_id.clone().unwrap_or_default();
                    seen.insert(known.path.clone());
                    sources.push(UsageSource {
                        cursor: known,
                        parent: RequestParent::Agent(agent),
                        tracked_catchup: true,
                    });
                }
                if let Some(main_path) = main_path.as_deref() {
                    for (path, agent) in discover_claude_subagents(main_path) {
                        if !seen.insert(path.clone()) {
                            continue;
                        }
                        let mut known = cursor(path, Some(agent.clone()))?;
                        if known.agent_type.is_none() {
                            known.agent_type =
                                crate::cmd_backfill::agent_type(std::path::Path::new(&known.path));
                        }
                        sources.push(UsageSource {
                            cursor: known,
                            parent: RequestParent::Agent(agent),
                            tracked_catchup: false,
                        });
                    }
                }
            }
            "SubagentStop" => {
                let agent = value
                    .get("agent_id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|id| !id.is_empty());
                let agent_path = field("agent_transcript_path");
                if let (Some(path), Some(agent)) = (agent_path.clone(), agent) {
                    let mut known = cursor(path, Some(agent.to_owned()))?;
                    if let Some(kind) = value
                        .get("agent_type")
                        .and_then(serde_json::Value::as_str)
                        .filter(|kind| !kind.is_empty())
                    {
                        known.agent_type = Some(kind.to_owned());
                    }
                    sources.push(UsageSource {
                        cursor: known,
                        parent: RequestParent::Agent(agent.to_owned()),
                        tracked_catchup: false,
                    });
                }
                // Claude can flush a trailing main-thread response after root
                // `Stop` right before a late `SubagentStop`; catch up main too.
                if let Some(main_path) = field("transcript_path") {
                    if agent_path.as_deref() != Some(main_path.as_str()) {
                        sources.push(UsageSource {
                            cursor: cursor(main_path, None)?,
                            parent: RequestParent::Context,
                            tracked_catchup: false,
                        });
                    }
                }
            }
            _ => {}
        },
        HarnessKind::Antigravity => match event {
            "PostInvocation" | "Stop" => {
                if let Some(agent_id) = parsed.agent_id.as_deref().filter(|id| !id.is_empty()) {
                    if let Some(path) = field("transcriptPath") {
                        let mut known = cursor(path, Some(agent_id.to_owned()))?;
                        if let Some(kind) = value
                            .get("agentType")
                            .or_else(|| value.get("agentName"))
                            .and_then(serde_json::Value::as_str)
                            .filter(|kind| {
                                (1..=64).contains(&kind.len())
                                    && kind
                                        .bytes()
                                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
                            })
                        {
                            known.agent_type = Some(kind.to_owned());
                        } else if known.agent_type.is_none() {
                            if let Some((_, Some(kind))) =
                                crate::cmd_backfill::lookup_antigravity_summary(
                                    std::path::Path::new(&known.path),
                                    agent_id,
                                )
                            {
                                known.agent_type = Some(kind);
                            }
                        }
                        sources.push(UsageSource {
                            cursor: known,
                            parent: RequestParent::Agent(agent_id.to_owned()),
                            tracked_catchup: false,
                        });
                    }
                } else {
                    if let Some(path) = field("transcriptPath") {
                        sources.push(UsageSource {
                            cursor: cursor(path, None)?,
                            parent: RequestParent::Context,
                            tracked_catchup: false,
                        });
                    }
                    if event == "Stop" {
                        for known in store.agent_transcripts(&parsed.session_id)? {
                            let agent = known.agent_id.clone().unwrap_or_default();
                            sources.push(UsageSource {
                                cursor: known,
                                parent: RequestParent::Agent(agent),
                                tracked_catchup: true,
                            });
                        }
                    }
                }
            }
            _ => {}
        },
        HarnessKind::Codex => match event {
            "Stop" | "SessionEnd" | "Interrupt" => {
                if let Some(path) = field("transcript_path") {
                    let parent = match parsed.agent_id.as_deref().filter(|id| !id.is_empty()) {
                        Some(id) => RequestParent::Agent(id.to_owned()),
                        None => RequestParent::Context,
                    };
                    sources.push(UsageSource {
                        cursor: cursor(path, parsed.agent_id.clone())?,
                        parent,
                        tracked_catchup: false,
                    });
                }
            }
            _ => {}
        },
    }
    Ok(sources)
}

/// Usage read for one event: the cursors to store once its rows commit, stale
/// cursors whose files vanished from disk to prune, and one group of responses
/// per session that reported them.
#[derive(Default)]
struct UsageRead {
    cursors: Vec<TranscriptCursor>,
    stale_cursors: Vec<String>,
    groups: Vec<Parsed>,
}

/// Read usage from every source, skipping (and logging) any transcript that
/// cannot be read: a missing usage record must never cost the event itself.
fn read_usage(
    store: &Store,
    harness: HarnessKind,
    value: &serde_json::Value,
    parsed: &Parsed,
) -> UsageRead {
    let sources = match usage_sources(store, harness, value, parsed) {
        Ok(sources) => sources,
        Err(_err) => {
            tracing::warn!("transcript cursors unavailable; usage not read for this event");
            return UsageRead::default();
        }
    };
    let mut read = UsageRead::default();
    let fallback_model = value.get("modelName").and_then(serde_json::Value::as_str);
    let second_precision = harness == HarnessKind::Antigravity;
    for UsageSource {
        cursor,
        parent,
        tracked_catchup,
    } in sources
    {
        let batch = match harness {
            HarnessKind::Claude => crate::transcript_usage::read(
                std::path::Path::new(&cursor.path),
                cursor.offset,
                cursor.file_id.as_deref(),
                crate::transcript_usage::LIMITS,
                &parent,
            ),
            HarnessKind::Antigravity => {
                let conv_id = match &parent {
                    RequestParent::Agent(id) if !id.is_empty() => id.as_str(),
                    _ => parsed.session_id.as_str(),
                };
                // Only apply the hook's `modelName` fallback to the executing
                // conversation itself — never when root `Stop` catches up a
                // child subagent transcript that may run a different model.
                let is_executing = match (&parsed.agent_id, &parent) {
                    (None, RequestParent::Context) => true,
                    (Some(exec), RequestParent::Agent(id)) => exec == id,
                    _ => false,
                };
                crate::antigravity_usage::read(
                    std::path::Path::new(&cursor.path),
                    cursor.offset,
                    cursor.file_id.as_deref(),
                    crate::transcript_usage::LIMITS,
                    conv_id,
                    &parent,
                    is_executing.then_some(fallback_model).flatten(),
                )
            }
            HarnessKind::Codex => {
                let model = value.get("model").and_then(serde_json::Value::as_str);
                let batch = match crate::rollout_usage::read(
                    std::path::Path::new(&cursor.path),
                    cursor.offset,
                    cursor.file_id.as_deref(),
                    crate::transcript_usage::LIMITS,
                    &parsed.session_id,
                    parsed.agent_id.as_deref(),
                    &parsed.cwd,
                    model,
                ) {
                    Ok(batch) => batch,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        tracing::debug!("codex rollout not present on disk for usage catch-up");
                        continue;
                    }
                    Err(err) => {
                        tracing::warn!(kind = ?err.kind(), "a codex rollout could not be read for usage catch-up");
                        continue;
                    }
                };
                for response in batch.responses {
                    match read
                        .groups
                        .iter_mut()
                        .find(|group| group.session_id == response.session_id)
                    {
                        Some(group) => group.ops.push(response.op),
                        None => read.groups.push(Parsed {
                            event_name: parsed.event_name.clone(),
                            session_id: response.session_id,
                            cwd: response.cwd,
                            transcript_path: None,
                            turn_id: None,
                            agent_id: None,
                            ops: vec![response.op],
                        }),
                    }
                }
                read.cursors.push(TranscriptCursor {
                    offset: batch.next_offset,
                    file_id: Some(batch.file_id),
                    ..cursor
                });
                continue;
            }
        };
        let batch = match batch {
            Ok(batch) => batch,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if tracked_catchup {
                    read.stale_cursors.push(cursor.path);
                    tracing::debug!("pruning stale cursor for removed subagent transcript");
                } else {
                    tracing::debug!("transcript not yet present on disk for usage read");
                }
                continue;
            }
            Err(err) => {
                tracing::warn!(kind = ?err.kind(), "a transcript could not be read for usage records");
                continue;
            }
        };
        group_responses(
            store,
            &mut read.groups,
            parsed,
            cursor.agent_type.as_deref(),
            batch.responses,
            second_precision,
        );
        read.cursors.push(TranscriptCursor {
            offset: batch.next_offset,
            file_id: Some(batch.file_id),
            ..cursor
        });
    }
    read
}

/// Credit each response to the session its line names, grouped by session.
fn group_responses(
    store: &Store,
    groups: &mut Vec<Parsed>,
    parsed: &Parsed,
    agent_type: Option<&str>,
    responses: Vec<crate::transcript_usage::Response>,
    second_precision: bool,
) {
    for response in responses {
        let Credited { owner, op, .. } = credit_with_precision(
            store,
            &parsed.session_id,
            agent_type,
            response,
            second_precision,
        );
        match groups.iter_mut().find(|group| group.session_id == owner) {
            Some(group) => group.ops.push(op),
            None => groups.push(Parsed {
                event_name: parsed.event_name.clone(),
                session_id: owner,
                cwd: parsed.cwd.clone(),
                transcript_path: None,
                turn_id: None,
                agent_id: None,
                ops: vec![op],
            }),
        }
    }
}

/// A transcript response credited to the session that produced it.
pub(crate) struct Credited {
    pub owner: String,
    pub op: SpanOp,
    /// Copied into this transcript from another session's.
    pub copied: bool,
}

/// Credit a response read from `reader`'s transcript to the session its
/// line names. This session's are assigned to the turn that was running at
/// the line's own time (a line that predates every known turn gets none) and
/// keep the reading subagent and its type; another session's (copied into a
/// fork) attach to that session's root, outside any turn and agent, marked
/// as a copy.
pub(crate) fn credit(
    store: &Store,
    reader: &str,
    agent_type: Option<&str>,
    response: crate::transcript_usage::Response,
) -> Credited {
    credit_with_precision(store, reader, agent_type, response, false)
}

pub(crate) fn credit_with_precision(
    store: &Store,
    reader: &str,
    agent_type: Option<&str>,
    mut response: crate::transcript_usage::Response,
    second_precision: bool,
) -> Credited {
    let owner = response
        .session_id
        .clone()
        .unwrap_or_else(|| reader.to_owned());
    let (at, agent_id) = match &response.op {
        SpanOp::ModelRequest {
            at_unix_nano,
            parent,
            ..
        } => {
            let agent = match parent {
                RequestParent::Agent(id) if !id.is_empty() => Some(id.clone()),
                _ => None,
            };
            (*at_unix_nano, agent)
        }
        _ => (None, None),
    };
    let copied = owner != reader;
    match (copied, at) {
        (false, Some(at)) => {
            // Antigravity transcript timestamps have 1-second resolution
            // (floored to the second), whereas PreInvocation records turn
            // starts with nanosecond precision. Look up using the end of that
            // second so a call starting later in the same second matches its
            // own turn.
            let lookup_at = if second_precision && at % 1_000_000_000 == 0 {
                at.saturating_add(999_999_999)
            } else {
                at
            };
            let turn = agent_id
                .as_deref()
                .and_then(|id| {
                    let scope = format!("{}:{reader}:agent:{}:{id}", reader.len(), id.len());
                    store.turn_at(&scope, lookup_at).ok().flatten()
                })
                .map_or_else(|| store.turn_at(reader, lookup_at), |turn| Ok(Some(turn)));
            match turn {
                Ok(Some(turn)) => crate::transcript_usage::stamp_turn(&mut response, &turn),
                Ok(None) => {}
                Err(_err) => {
                    tracing::warn!("turn boundaries unavailable; usage left without a turn")
                }
            }
        }
        (false, None) => {}
        // The collector records a copy only when nothing is stored for
        // that response, so it never displaces the original's turn,
        // parent, agent or resource.
        (true, _) => {
            if let SpanOp::ModelRequest { parent, attrs, .. } = &mut response.op {
                *parent = RequestParent::Context;
                attrs.push(("gently.usage.copied".into(), "true".into()));
            }
        }
    }
    if let (
        SpanOp::ModelRequest {
            parent: RequestParent::Agent(_),
            attrs,
            ..
        },
        Some(kind),
    ) = (&mut response.op, agent_type)
    {
        attrs.push(("gently.agent_type".into(), kind.into()));
    }
    Credited {
        owner,
        op: response.op,
        copied,
    }
}

/// The one-line `systemMessage` JSON for a stalled export, or `None` when the
/// queue is not stalled.
fn stalled_warning(state: &ExportState, now: u64, window_secs: u64) -> Option<String> {
    let loud = match state {
        ExportState::Stalled { .. } => true,
        // Only a rejection within the window: old quarantine is for status.
        ExportState::Rejecting {
            newest_unix_nano, ..
        } => !export_state::is_stale(now, *newest_unix_nano, window_secs),
        ExportState::Idle | ExportState::Flowing => false,
    };
    loud.then(|| {
        serde_json::json!({
            "systemMessage": format!(
                "{} \u{2014} run `gently status`",
                export_state::summary(state, now)
            )
        })
        .to_string()
    })
}

/// SessionStart only, and only when the user has not disabled the warning.
fn session_start_warning(cfg: &Config, store: &Store, event: &str) -> Option<String> {
    let stale_after_secs = match (event, cfg.stale_export_warning_hours) {
        ("SessionStart", hours) if hours > 0 => hours.saturating_mul(3600),
        _ => return None,
    };
    let now = now_nanos();
    match export_state::current(store, now, stale_after_secs) {
        Ok(state) => stalled_warning(&state, now, stale_after_secs),
        Err(_) => {
            tracing::warn!("could not classify export state for the SessionStart warning");
            None
        }
    }
}

fn advance_cursors(
    store: &Store,
    session_id: &str,
    cursors: &[TranscriptCursor],
) -> anyhow::Result<()> {
    for cursor in cursors {
        store.set_transcript_cursor(session_id, cursor, now_nanos())?;
    }
    Ok(())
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
        let mut owned_raw_refs = std::collections::BTreeSet::new();
        for span in &spans {
            for (k, v) in &span.attributes {
                if k.ends_with(".raw_ref") {
                    owned_raw_refs.insert((k.clone(), v.clone()));
                }
            }
        }
        if let Some(raw) = &prepared_raw {
            for (_, attrs_json) in store.open_span_attributes_with_reference(raw.reference())? {
                if let Ok(open_attrs) = serde_json::from_str::<gently_harness::Attrs>(&attrs_json) {
                    for (k, v) in open_attrs {
                        if k.ends_with(".raw_ref") {
                            owned_raw_refs.insert((k, v));
                        }
                    }
                }
            }
        }
        let mut receipt = hook_receipt(parsed, value, now, turn_id.as_deref(), &owned_raw_refs)?;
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
    // An event's rows commit together with its ciphertext and lifecycle state.
    for row in rows(vec![spans], |spans| envelope(cfg, resource, spans))? {
        store.outbox_enqueue(&row)?;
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

/// Queue usage read for an event, with its cursors, in rows of its own.
/// Another session's responses carry that session's resource.
fn enqueue_usage(
    store: &Store,
    cfg: &Config,
    harness_name: &str,
    parsed: &Parsed,
    resource: &Resource,
    usage: &UsageRead,
) -> anyhow::Result<()> {
    let now = now_nanos();
    for group in &usage.groups {
        let spans = apply(store, group, now)?;
        let resource = match group.session_id == parsed.session_id {
            true => resource.clone(),
            false => Resource::new(&group.session_id, harness_name, &group.cwd),
        };
        for row in rows(vec![spans], |spans| envelope(cfg, &resource, spans))? {
            store.outbox_enqueue(&row)?;
        }
    }
    for path in &usage.stale_cursors {
        store.delete_transcript_cursor(path)?;
    }
    advance_cursors(store, &parsed.session_id, &usage.cursors)
}

/// Collector limits per request (worker `MAX_INGEST_SPANS` and
/// `MAX_REQUEST_BYTES`, 1 MiB) with room for the exporter to coalesce. The
/// exporter can split a batch down to one row but never a row itself, so every
/// row must be acceptable alone.
const ROW_MAX_SPANS: usize = 32;
const ROW_MAX_BYTES: usize = 768 * 1024;

/// Serialized outbox rows for groups of spans. A group never shares a row with
/// another, so one group's volume cannot cost another group its delivery; each
/// row stays within the collector's span and byte limits. A single span larger
/// than the byte limit still gets a row of its own.
pub(crate) fn rows(
    groups: Vec<Vec<Span>>,
    envelope: impl Fn(Vec<Span>) -> OtlpRequest,
) -> anyhow::Result<Vec<String>> {
    let mut rows = Vec::new();
    let mut pending: Vec<Vec<Span>> = groups
        .into_iter()
        .flat_map(|group| {
            group
                .chunks(ROW_MAX_SPANS)
                .map(<[Span]>::to_vec)
                .collect::<Vec<_>>()
        })
        .rev()
        .collect();
    while let Some(chunk) = pending.pop() {
        let row = serde_json::to_string(&envelope(chunk.clone()))?;
        match (row.len() > ROW_MAX_BYTES, chunk.len()) {
            (true, len) if len > 1 => {
                let (head, tail) = chunk.split_at(len / 2);
                pending.push(tail.to_vec());
                pending.push(head.to_vec());
            }
            _ => rows.push(row),
        }
    }
    Ok(rows)
}

pub(crate) fn envelope(cfg: &Config, resource: &Resource, spans: Vec<Span>) -> OtlpRequest {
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
    req
}

/// True when the event is an instant marker: its span is already the whole
/// observation, so a `hook:` receipt would duplicate it. A marker may also
/// settle invocations it answered; those close their own spans. Lifecycle ops
/// (tool, turn, session, agent) update aggregates whose attrs a later event
/// replaces, so those keep their receipt.
fn is_point_event(parsed: &Parsed) -> bool {
    let marker = |op: &SpanOp| {
        matches!(
            op,
            SpanOp::Mark { .. } | SpanOp::MarkContext { .. } | SpanOp::ModelRequest { .. }
        )
    };
    parsed.ops.iter().any(marker)
        && parsed
            .ops
            .iter()
            .all(|op| marker(op) || matches!(op, SpanOp::SettleTools { .. }))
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
        let (SpanOp::Mark { attrs, .. }
        | SpanOp::MarkContext { attrs, .. }
        | SpanOp::ModelRequest { attrs, .. }) = op
        else {
            continue;
        };
        attrs.push(("gently.hook_payload.bytes".into(), bytes.clone()));
        if let Some(raw) = raw {
            attrs.push(("gently.hook_payload.raw_ref".into(), raw.reference().into()));
        }
    }
    Ok(folded)
}

/// Enrich Antigravity subagent `OpenSession`/`TouchAgent` spans with public
/// `gently.agent_type` and nested `gently.parent_agent_id` from
/// `conversation_summaries.db` when Antigravity's hook payload omits them.
fn enrich_antigravity_agent_metadata(raw: &serde_json::Value, parsed: &mut Parsed) {
    let Some(agent_id) = parsed.agent_id.as_deref().filter(|id| !id.is_empty()) else {
        return;
    };
    let has_agent_op = parsed
        .ops
        .iter()
        .any(|op| matches!(op, SpanOp::OpenSession { .. } | SpanOp::TouchAgent { .. }));
    if !has_agent_op {
        return;
    }
    let Some(transcript_path_str) = raw
        .get("transcriptPath")
        .and_then(serde_json::Value::as_str)
        .filter(|p| !p.is_empty())
    else {
        return;
    };
    let Some((parent_id, agent_name)) = crate::cmd_backfill::lookup_antigravity_summary(
        std::path::Path::new(transcript_path_str),
        agent_id,
    ) else {
        return;
    };
    let parent_agent = parent_id.filter(|pid| pid != &parsed.session_id && pid != agent_id);
    for op in &mut parsed.ops {
        let attrs = match op {
            SpanOp::OpenSession { attrs } | SpanOp::TouchAgent { attrs, .. } => attrs,
            _ => continue,
        };
        if let Some(kind) = &agent_name {
            if !attrs.iter().any(|(k, _)| k == "gently.agent_type") {
                attrs.push(("gently.agent_type".into(), kind.clone()));
            }
        }
        if let Some(pid) = &parent_agent {
            if !attrs.iter().any(|(k, _)| k == "gently.parent_agent_id") {
                attrs.push(("gently.parent_agent_id".into(), pid.clone()));
            }
        }
    }
}

fn enrich_antigravity_parsed(
    store: &Store,
    raw: &serde_json::Value,
    parsed: &mut Parsed,
    extra_raw_fields: &mut std::collections::BTreeMap<String, zeroize::Zeroizing<String>>,
) {
    let Some(transcript_path_str) = parsed
        .transcript_path
        .as_deref()
        .or_else(|| {
            raw.get("transcriptPath")
                .and_then(serde_json::Value::as_str)
        })
        .filter(|p| !p.is_empty())
    else {
        return;
    };
    let transcript_path = std::path::Path::new(transcript_path_str);

    for op in &mut parsed.ops {
        if let SpanOp::OpenTurn { attrs } = op {
            let initial_steps = attrs
                .iter()
                .find(|(k, _)| k == "gently.initial_num_steps")
                .and_then(|(_, v)| v.parse::<u64>().ok());
            if let Some(steps) = initial_steps {
                if antigravity_transcript::is_continuation_wakeup(transcript_path, steps)
                    == Some(true)
                {
                    attrs.retain(|(k, _)| k != "gently.prompt.bytes");
                    attrs.push(("gently.turn_trigger".into(), "continuation".into()));
                }
            }
        }
    }

    let needs_assistant = parsed.ops.iter().any(|op| {
        matches!(op, SpanOp::CloseTurn { attrs, .. } if !attrs.iter().any(|(k, _)| k == "gently.assistant.bytes"))
    });
    if !needs_assistant {
        return;
    }

    let root = &parsed.session_id;
    let scope_owned = parsed
        .agent_id
        .as_ref()
        .map(|id| format!("{}:{root}:agent:{}:{id}", root.len(), id.len()));
    let scope = scope_owned.as_deref().unwrap_or(root);
    let turn_key = match parsed.turn_id.as_deref() {
        Some(tid) => format!("turn:{tid}"),
        None => format!("turn:{}", store.current_turn(scope).unwrap_or(0)),
    };
    let min_step = store
        .peek_open(scope, &turn_key)
        .ok()
        .flatten()
        .and_then(|open| serde_json::from_str::<gently_harness::Attrs>(&open.attrs_json).ok())
        .and_then(|attrs| {
            attrs
                .into_iter()
                .find(|(k, _)| k == "gently.initial_num_steps")
                .and_then(|(_, v)| v.parse::<u64>().ok())
        });

    if let Some(assistant) =
        antigravity_transcript::extract_turn_assistant(transcript_path, min_step)
    {
        let byte_len = assistant.len().to_string();
        for op in &mut parsed.ops {
            if let SpanOp::CloseTurn { attrs, .. } = op {
                if !attrs.iter().any(|(k, _)| k == "gently.assistant.bytes") {
                    attrs.push(("gently.assistant.bytes".into(), byte_len.clone()));
                }
            }
        }
        extra_raw_fields.insert("gently.assistant".into(), assistant);
    }
}

fn hook_receipt(
    parsed: &Parsed,
    value: &serde_json::Value,
    now: u64,
    turn_id: Option<&str>,
    owned_raw_refs: &std::collections::BTreeSet<(String, String)>,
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
    // Records read or settled alongside the event are not its metadata.
    let observed = parsed
        .ops
        .iter()
        .filter(|op| !matches!(op, SpanOp::ModelRequest { .. } | SpanOp::SettleTools { .. }));
    for op in observed {
        if let SpanOp::OpenTool {
            tool_use_id: Some(id),
            ..
        }
        | SpanOp::CloseTool {
            tool_use_id: Some(id),
            ..
        } = op
        {
            if !id.is_empty()
                && !attrs
                    .iter()
                    .any(|(existing, _)| existing == "gently.hook.tool_use_id")
            {
                attrs.push(("gently.hook.tool_use_id".into(), id.clone()));
            }
        }
        for (key, value) in op.observation_attrs() {
            if key.ends_with(".raw_ref") && owned_raw_refs.contains(&(key.clone(), value.clone())) {
                continue;
            }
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
        // PostModelRequest is frequent and async; it waits for the next flush.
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
pub(crate) fn maybe_spawn_export(cfg: &Config, force: bool) {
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
    fn a_subagent_keeps_its_own_responses_and_not_copies_of_another_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        store.record_turn_start("s", "turn-1", 10).unwrap();
        let line = |session: &str| {
            serde_json::json!({"type": "assistant", "sessionId": session,
                "timestamp": "1970-01-01T00:00:01Z",
                "message": {"id": "msg_1", "model": "model-a", "usage": {"input_tokens": 1}}})
        };
        let attrs = |credited: &Credited| credited.op.observation_attrs().clone();
        let agent = RequestParent::Agent("a1".into());
        let read = |session: &str| {
            let (_, response) = crate::transcript_usage::usage_op(&line(session), &agent).unwrap();
            credit(&store, "s", Some("Explore"), response)
        };
        let own = read("s");
        assert!(!own.copied);
        assert!(
            matches!(&own.op, SpanOp::ModelRequest { parent: RequestParent::Agent(a), .. } if a == "a1")
        );
        assert!(attrs(&own).contains(&("gently.agent_type".into(), "Explore".into())));
        assert!(attrs(&own).contains(&("gently.turn_id".into(), "turn-1".into())));
        let copy = read("other");
        assert!(copy.copied);
        assert_eq!(copy.owner, "other");
        assert!(matches!(
            &copy.op,
            SpanOp::ModelRequest {
                parent: RequestParent::Context,
                ..
            }
        ));
        let copied = attrs(&copy);
        assert!(copied.contains(&("gently.usage.copied".into(), "true".into())));
        assert!(!copied
            .iter()
            .any(|(k, _)| k == "gently.agent_type" || k == "gently.turn_id"));
    }

    fn span(n: usize, attr_bytes: usize) -> Span {
        Span {
            trace_id: TraceId::from_session("s"),
            span_id: SpanId::derive("s", &format!("k{n}")),
            parent_span_id: None,
            name: format!("s{n}"),
            kind: SpanKind::Internal,
            start_unix_nano: 1,
            end_unix_nano: 1,
            status: Status::Unset,
            attributes: vec![("gently.synthetic".into(), "x".repeat(attr_bytes))],
        }
    }

    #[test]
    fn rows_keep_groups_apart_and_respect_span_and_byte_limits() {
        let resource = Resource::new("s", "codex", "/w");
        let wrap = |spans: Vec<Span>| OtlpRequest::single(&resource, spans);
        let small: Vec<Span> = (0..70).map(|n| span(n, 10)).collect();
        let large: Vec<Span> = (100..104).map(|n| span(n, 300 * 1024)).collect();
        let lone: Vec<Span> = vec![span(200, 10)];
        let rows = rows(vec![small, large, lone], wrap).unwrap();
        let counts: Vec<usize> = rows
            .iter()
            .map(|row| {
                serde_json::from_str::<OtlpRequest>(row)
                    .unwrap()
                    .span_count()
            })
            .collect();
        assert_eq!(counts, [32, 32, 6, 2, 2, 1]);
        assert!(rows.iter().all(|row| row.len() <= ROW_MAX_BYTES));
        // One oversized span is still queued, alone.
        let huge = rows_for(vec![vec![span(300, ROW_MAX_BYTES)]]);
        assert_eq!(huge.len(), 1);
        assert!(rows_for(vec![vec![]]).is_empty());
    }

    fn rows_for(groups: Vec<Vec<Span>>) -> Vec<String> {
        let resource = Resource::new("s", "codex", "/w");
        rows(groups, |spans| OtlpRequest::single(&resource, spans)).unwrap()
    }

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
