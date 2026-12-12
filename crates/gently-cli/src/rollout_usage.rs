//! Per-response token usage from Codex rollouts, for `gently usage backfill`.
//!
//! A rollout (`rollout-*.jsonl`, or `.jsonl.zst` once archived) holds one
//! thread. Codex writes one `token_usage_record` line per model response,
//! keyed by its `response_id` and carrying that response's own usage, its
//! thread, root session and turn. Those records are the only per-response
//! source: `event_msg/token_count` repeats, and a forked or guardian thread
//! starts its running total at the parent's, so it is never read. A
//! compaction response has a record too; the `compacted` line names it.
//!
//! The thread's kind comes from its first `session_meta` (a spawned subagent's
//! file repeats its parent's later), the model, effort and cwd from the
//! `turn_context` of the record's turn. Only counts, enumerations and
//! identifiers leave this module.

use gently_core::Status;
use gently_harness::{Attrs, RequestIdentity, RequestParent, SpanOp};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// What kind of thread a rollout records, from its first `session_meta`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadKind {
    /// A user-started thread.
    Main,
    /// A thread spawned by another thread, with its role (`default` when it
    /// has none, as Codex's hooks report it).
    Spawned { role: String },
    /// An internal subagent thread: guardian auto-review and the like.
    Internal { name: String },
}

/// The thread a rollout records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    pub id: String,
    pub session_id: String,
    pub cwd: String,
    pub kind: ThreadKind,
}

/// One rollout line, as far as usage is concerned.
#[derive(Clone, Debug, PartialEq)]
pub enum Line {
    Meta(Thread),
    TurnContext(TurnContext),
    Record(Record),
    Compacted { response_id: String },
    Other,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnContext {
    pub turn_id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub cwd: Option<String>,
}

/// One response's own usage, as Codex recorded it.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub response_id: String,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub at_unix_nano: Option<u64>,
    pub usage: Vec<(&'static str, u64)>,
}

/// Token counts of a record (`codex_protocol::TokenUsage`), as the
/// `PostModelRequest` hook reports them.
const USAGE_FIELDS: [&str; 6] = [
    "input_tokens",
    "cached_input_tokens",
    "cache_write_input_tokens",
    "output_tokens",
    "reasoning_output_tokens",
    "total_tokens",
];

/// Classify one parsed rollout line.
pub fn classify(line: &Value) -> Line {
    let payload = match line.get("payload") {
        Some(payload) if payload.is_object() => payload,
        _ => return Line::Other,
    };
    match line.get("type").and_then(Value::as_str) {
        Some("session_meta") => thread(payload).map_or(Line::Other, Line::Meta),
        Some("turn_context") => match token(payload.get("turn_id")) {
            Some(turn_id) => Line::TurnContext(TurnContext {
                turn_id,
                model: token(payload.get("model")),
                effort: token(payload.get("effort")).or_else(|| {
                    token(
                        payload
                            .get("collaboration_mode")
                            .and_then(|mode| mode.get("settings"))
                            .and_then(|settings| settings.get("reasoning_effort")),
                    )
                }),
                cwd: payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            }),
            None => Line::Other,
        },
        Some("token_usage_record") => record(line, payload).map_or(Line::Other, Line::Record),
        Some("compacted") => token(payload.get("compaction_response_id"))
            .map_or(Line::Other, |response_id| Line::Compacted { response_id }),
        _ => Line::Other,
    }
}

fn thread(payload: &Value) -> Option<Thread> {
    let id = token(payload.get("id"))?;
    let session_id = token(payload.get("session_id")).unwrap_or_else(|| id.clone());
    let subagent = payload
        .get("source")
        .and_then(|source| source.get("subagent"));
    let kind = match subagent {
        None => ThreadKind::Main,
        Some(subagent) => match (subagent.get("thread_spawn"), subagent.get("other")) {
            (Some(spawn), _) => ThreadKind::Spawned {
                role: token(spawn.get("agent_role")).unwrap_or_else(|| "default".into()),
            },
            (None, Some(other)) => ThreadKind::Internal {
                name: token(Some(other)).unwrap_or_else(|| "internal".into()),
            },
            (None, None) => ThreadKind::Internal {
                name: token(Some(subagent)).unwrap_or_else(|| "internal".into()),
            },
        },
    };
    Some(Thread {
        id,
        session_id,
        cwd: payload
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        kind,
    })
}

fn record(line: &Value, payload: &Value) -> Option<Record> {
    let usage = payload.get("usage").filter(|usage| usage.is_object())?;
    Some(Record {
        response_id: token(payload.get("response_id"))?,
        session_id: token(payload.get("session_id")),
        thread_id: token(payload.get("thread_id")),
        turn_id: token(payload.get("turn_id")),
        at_unix_nano: line
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(crate::transcript_usage::parse_utc_timestamp),
        usage: USAGE_FIELDS
            .iter()
            .filter_map(
                |field| match (*field, usage.get(field).and_then(Value::as_u64)) {
                    (field, Some(count)) if count <= 1_000_000_000_000 => Some((field, count)),
                    (field, Some(_)) => Some((field, 1_000_000_000_001)),
                    // Always present: without it a span carries no usage source
                    // either, and the collector would read its input as uncached.
                    ("cached_input_tokens", None) => Some(("cached_input_tokens", 0)),
                    (_, None) => None,
                },
            )
            .collect(),
    })
    .filter(|rec| {
        rec.usage
            .iter()
            .all(|(_, count)| *count <= 1_000_000_000_000)
    })
}

/// One response read from a rollout, ready to become a span.
#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub response_id: String,
    /// The root session: the trace the response belongs to.
    pub session_id: String,
    pub cwd: String,
    pub at_unix_nano: Option<u64>,
    /// The record is of the file's own thread. A forked thread's file
    /// repeats records of the thread it was forked from: those are copies.
    pub own: bool,
    pub op: SpanOp,
}

/// The lines of one rollout folded into its responses. Records are held
/// until the file ends, because the `compacted` line naming a compaction
/// response can follow its record.
#[derive(Default)]
pub struct Rollout {
    thread: Option<Thread>,
    turns: HashMap<String, TurnContext>,
    last_turn: Option<TurnContext>,
    records: Vec<(Record, Option<TurnContext>)>,
    compactions: HashSet<String>,
}

const MAX_ROLLOUT_RECORDS: usize = 200_000;

impl Rollout {
    /// The thread, once the first `session_meta` has been seen.
    pub fn thread(&self) -> Option<&Thread> {
        self.thread.as_ref()
    }

    pub fn push(&mut self, line: Line) {
        match line {
            Line::Meta(thread) if self.thread.is_none() => self.thread = Some(thread),
            Line::Meta(_) | Line::Other => {}
            Line::TurnContext(turn) => {
                if self.turns.len() < MAX_ROLLOUT_RECORDS {
                    self.turns.insert(turn.turn_id.clone(), turn.clone());
                }
                self.last_turn = Some(turn);
            }
            Line::Record(record) => {
                if self.records.len() >= MAX_ROLLOUT_RECORDS {
                    return;
                }
                let turn = record
                    .turn_id
                    .as_ref()
                    .and_then(|id| self.turns.get(id))
                    .or(self.last_turn.as_ref())
                    .cloned();
                self.records.push((record, turn));
            }
            Line::Compacted { response_id } => {
                if self.compactions.len() < MAX_ROLLOUT_RECORDS {
                    self.compactions.insert(response_id);
                }
            }
        }
    }

    /// Every record as a response. A record of a thread other than the
    /// file's own keeps its own thread and session; without a session_meta
    /// there is no thread kind, so the record's own ids decide.
    pub fn finish(self) -> Vec<Response> {
        let Rollout {
            thread,
            records,
            compactions,
            ..
        } = self;
        records
            .into_iter()
            .filter_map(|(record, turn)| response(thread.as_ref(), &compactions, record, turn))
            .collect()
    }
}

fn response(
    thread: Option<&Thread>,
    compactions: &HashSet<String>,
    record: Record,
    turn: Option<TurnContext>,
) -> Option<Response> {
    let session_id = record
        .session_id
        .clone()
        .or_else(|| thread.map(|t| t.session_id.clone()))?;
    let thread_id = record
        .thread_id
        .clone()
        .or_else(|| thread.map(|t| t.id.clone()))
        .unwrap_or_else(|| session_id.clone());
    // The file's kind applies to its own thread's records only; another
    // thread's (copied into a fork) keeps its ids and claims no type.
    let own = thread.is_some_and(|t| t.id == thread_id);
    let kind = match (own, thread) {
        (true, Some(t)) => Some(t.kind.clone()),
        _ if thread_id == session_id => Some(ThreadKind::Main),
        _ => None,
    };
    let turn = turn.filter(|turn| {
        record
            .turn_id
            .as_deref()
            .is_none_or(|id| id == turn.turn_id)
    });
    let mut attrs: Attrs = vec![
        ("gently.event".into(), "RolloutUsage".into()),
        ("gently.response_id".into(), record.response_id.clone()),
        ("gently.thread_id".into(), thread_id.clone()),
    ];
    if let Some(model) = turn.as_ref().and_then(|t| t.model.clone()) {
        attrs.push(("gently.model".into(), model));
    }
    if let Some(effort) = turn.as_ref().and_then(|t| t.effort.clone()) {
        attrs.push(("gently.effort".into(), effort));
    }
    if compactions.contains(&record.response_id) {
        attrs.push(("gently.request_kind".into(), "compaction".into()));
    }
    for (field, count) in &record.usage {
        attrs.push((format!("gently.usage.{field}"), count.to_string()));
    }
    // A turn id Codex itself recorded for this response: the hook's turn_id.
    if let Some(turn_id) = &record.turn_id {
        attrs.push(("gently.turn_id".into(), turn_id.clone()));
    }
    let parent = match &kind {
        Some(ThreadKind::Main) => RequestParent::Context,
        Some(ThreadKind::Spawned { role: name } | ThreadKind::Internal { name }) => {
            if !name.is_empty() {
                attrs.push(("gently.agent_type".into(), name.clone()));
            }
            RequestParent::Agent(thread_id.clone())
        }
        None => RequestParent::Agent(thread_id.clone()),
    };
    let cwd = turn
        .and_then(|t| t.cwd)
        .or_else(|| thread.map(|t| t.cwd.clone()))
        .unwrap_or_default();
    Some(Response {
        response_id: record.response_id.clone(),
        session_id,
        cwd,
        at_unix_nano: record.at_unix_nano,
        own,
        op: SpanOp::ModelRequest {
            key: record.response_id,
            identity: RequestIdentity::Response,
            at_unix_nano: record.at_unix_nano,
            parent,
            status: Status::Ok,
            attrs,
        },
    })
}

/// One bounded incremental read of a live Codex rollout `.jsonl`.
pub struct RolloutBatch {
    pub responses: Vec<Response>,
    pub next_offset: u64,
    pub file_id: String,
}

/// Incrementally read complete lines of a Codex rollout `.jsonl` from `from`
/// (or 0 if the file rotated/shrank), up to `limits`. Captures compaction and
/// internal `token_usage_record` calls that do not emit `PostModelRequest` hooks.
#[allow(clippy::too_many_arguments)]
pub fn read(
    path: &Path,
    from: u64,
    known_file: Option<&str>,
    limits: crate::transcript_usage::Limits,
    session_id: &str,
    agent_id: Option<&str>,
    cwd: &str,
    fallback_model: Option<&str>,
) -> std::io::Result<RolloutBatch> {
    let mut file = crate::local_raw::open_regular_owned_file(path).map_err(|err| {
        let kind = err
            .downcast_ref::<std::io::Error>()
            .map_or(std::io::ErrorKind::InvalidInput, std::io::Error::kind);
        std::io::Error::new(kind, err.to_string())
    })?;
    let file_id = crate::transcript_usage::file_id(&mut file)?;
    let len = file.metadata()?.len();
    let start = match known_file {
        Some(known) if known == file_id && from <= len => from,
        _ => 0,
    };
    if start == len {
        return Ok(RolloutBatch {
            responses: Vec::new(),
            next_offset: start,
            file_id,
        });
    }
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    file.take(limits.bytes.min(len - start))
        .read_to_end(&mut buf)?;

    let mut rollout = Rollout::default();
    let mut record_count = 0usize;
    let mut consumed = 0usize;
    while let Some(end) = buf[consumed..].iter().position(|b| *b == b'\n') {
        let line = &buf[consumed..consumed + end];
        let interesting = [
            &b"\"session_meta\""[..],
            b"\"turn_context\"",
            b"\"token_usage_record\"",
            b"\"compacted\"",
        ]
        .iter()
        .any(|marker| line.windows(marker.len()).any(|w| w == *marker));
        if interesting {
            if let Ok(val) = serde_json::from_slice::<Value>(line) {
                let classified = classify(&val);
                if matches!(classified, Line::Record(_)) {
                    if record_count == limits.responses {
                        break;
                    }
                    record_count += 1;
                }
                rollout.push(classified);
            }
        }
        consumed += end + 1;
    }
    let consumed = match consumed {
        0 if buf.len() as u64 >= limits.bytes && !buf.contains(&b'\n') => buf.len(),
        n => n,
    };
    // Incremental reads starting past line 0 missed `session_meta`; seed from hook context.
    if rollout.thread.is_none() && !session_id.is_empty() {
        rollout.thread = Some(Thread {
            id: agent_id.unwrap_or(session_id).to_owned(),
            session_id: session_id.to_owned(),
            cwd: cwd.to_owned(),
            kind: match agent_id {
                None => ThreadKind::Main,
                Some(_) => ThreadKind::Spawned {
                    role: String::new(),
                },
            },
        });
    }
    let fallback_model = fallback_model
        .filter(|m| {
            (1..=128).contains(&m.len())
                && m.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@".contains(&b))
        })
        .map(str::to_owned);
    let mut responses = rollout.finish();
    for resp in &mut responses {
        if resp.cwd.is_empty() {
            resp.cwd = cwd.to_owned();
        }
        if let SpanOp::ModelRequest { attrs, .. } = &mut resp.op {
            if let Some(model) = &fallback_model {
                if !attrs.iter().any(|(k, _)| k == "gently.model") {
                    attrs.push(("gently.model".into(), model.clone()));
                }
            }
            // Mark as rollout-origin so live PostModelRequest hooks (rank 2)
            // always take precedence while compaction / internal calls still land.
            attrs.push(("gently.usage.copied".into(), "true".into()));
            attrs.push((
                "gently.usage.backfill".into(),
                if resp.own { "original" } else { "copy" }.into(),
            ));
        }
    }
    Ok(RolloutBatch {
        responses,
        next_offset: start + consumed as u64,
        file_id,
    })
}

/// A short machine identifier, never free text.
fn token(value: Option<&Value>) -> Option<String> {
    let value = value?.as_str()?;
    let ok = (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@".contains(&b));
    ok.then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Shapes of Codex 0.158–0.172 rollout lines; every value is invented.
    fn meta(id: &str, session: &str, source: Value) -> Value {
        json!({"timestamp": "2026-11-07T19:51:52.374Z", "type": "session_meta",
            "payload": {"id": id, "session_id": session, "cwd": "/invented/w", "source": source,
                "base_instructions": {"text": "invented private instructions"}}})
    }

    fn turn(turn_id: &str, model: &str, effort: &str) -> Value {
        json!({"timestamp": "2026-11-07T19:51:53.190Z", "type": "turn_context",
            "payload": {"turn_id": turn_id, "cwd": "/invented/w/sub", "model": model, "effort": effort,
                "collaboration_mode": {"settings": {"developer_instructions": "invented private text"}}}})
    }

    fn record(id: &str, thread: &str, session: &str, turn_id: &str, input: u64) -> Value {
        let usage = json!({"input_tokens": input, "cached_input_tokens": input / 2,
            "cache_write_input_tokens": 0, "output_tokens": 7, "reasoning_output_tokens": 3,
            "total_tokens": input + 7});
        json!({"timestamp": "2026-11-07T19:51:58.983Z", "type": "token_usage_record",
            "payload": {"thread_id": thread, "turn_id": turn_id, "session_id": session,
                "response_id": id, "usage": usage, "turn_token_usage": usage, "thread_token_usage": usage}})
    }

    fn fold(lines: &[Value]) -> Vec<Response> {
        let mut rollout = Rollout::default();
        for line in lines {
            rollout.push(classify(line));
        }
        rollout.finish()
    }

    fn attr<'a>(response: &'a Response, key: &str) -> Option<&'a str> {
        response
            .op
            .observation_attrs()
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn a_main_thread_record_carries_its_turn_model_effort_and_counts_only() {
        let responses = fold(&[
            meta("root", "root", json!("vscode")),
            turn("t1", "model-a", "high"),
            json!({"type": "response_item", "payload": {"type": "message", "content": "invented private reply"}}),
            record("resp-1", "root", "root", "t1", 100),
            json!({"type": "event_msg", "payload": {"type": "token_count",
                "info": {"total_token_usage": {"input_tokens": 999_999}}}}),
        ]);
        let [response] = &responses[..] else {
            panic!("one response: {responses:?}")
        };
        assert_eq!(response.session_id, "root");
        assert_eq!(response.cwd, "/invented/w/sub");
        assert_eq!(response.at_unix_nano, Some(1_794_081_118_983_000_000));
        let SpanOp::ModelRequest {
            key,
            identity,
            parent,
            ..
        } = &response.op
        else {
            panic!("model request")
        };
        assert_eq!(
            (key.as_str(), *identity),
            ("resp-1", RequestIdentity::Response)
        );
        assert_eq!(*parent, RequestParent::Context);
        for (k, v) in [
            ("gently.model", "model-a"),
            ("gently.effort", "high"),
            ("gently.turn_id", "t1"),
            ("gently.thread_id", "root"),
            ("gently.usage.input_tokens", "100"),
            ("gently.usage.cached_input_tokens", "50"),
            ("gently.usage.reasoning_output_tokens", "3"),
        ] {
            assert_eq!(attr(response, k), Some(v), "{k}");
        }
        assert_eq!(attr(response, "gently.agent_type"), None);
        assert_eq!(attr(response, "gently.usage.source"), None);
        let text = format!("{responses:?}");
        assert!(!text.contains("invented private"));
        assert!(!text.contains("999999"));
    }

    #[test]
    fn spawned_guardian_and_compaction_responses_are_told_apart() {
        let spawned = fold(&[
            meta(
                "child",
                "root",
                json!({"subagent": {"thread_spawn": {"parent_thread_id": "root", "depth": 1,
                "agent_nickname": "Invented", "agent_role": null}}}),
            ),
            // A forked child's file repeats its parent's session_meta.
            meta("root", "root", json!("vscode")),
            turn("t2", "model-b", "low"),
            record("resp-2", "child", "root", "t2", 10),
        ]);
        assert_eq!(attr(&spawned[0], "gently.agent_type"), Some("default"));
        assert!(matches!(&spawned[0].op,
            SpanOp::ModelRequest { parent: RequestParent::Agent(id), .. } if id == "child"));

        let guardian = fold(&[
            meta("review", "root", json!({"subagent": {"other": "guardian"}})),
            turn("t3", "model-review", "low"),
            record("resp-3", "review", "root", "t3", 10),
        ]);
        assert_eq!(attr(&guardian[0], "gently.agent_type"), Some("guardian"));

        let compaction = fold(&[
            meta("root", "root", json!("cli")),
            turn("t4", "model-a", "high"),
            record("resp-4", "root", "root", "t4", 10),
            json!({"type": "compacted", "payload": {"message": "invented private summary",
                "compaction_response_id": "resp-4"}}),
            record("resp-5", "root", "root", "t4", 20),
        ]);
        assert_eq!(compaction.len(), 2);
        assert_eq!(
            attr(&compaction[0], "gently.request_kind"),
            Some("compaction")
        );
        assert_eq!(attr(&compaction[1], "gently.request_kind"), None);
    }

    #[test]
    fn a_record_without_a_cached_count_says_zero_so_its_input_reads_as_inclusive() {
        let mut bare = record("resp-z", "root", "root", "t1", 1_000);
        bare["payload"]["usage"] = json!({"input_tokens": 1_000, "cached_input_tokens": null,
            "cache_write_input_tokens": 200, "output_tokens": 5});
        let responses = fold(&[meta("root", "root", json!("cli")), bare]);
        assert_eq!(
            attr(&responses[0], "gently.usage.cached_input_tokens"),
            Some("0")
        );
        assert_eq!(
            attr(&responses[0], "gently.usage.reasoning_output_tokens"),
            None
        );
    }

    #[test]
    fn records_without_a_response_id_or_usage_are_not_responses() {
        let mut no_id = record("resp-x", "root", "root", "t1", 1);
        no_id["payload"]["response_id"] = json!("invented free text with spaces");
        let mut no_usage = record("resp-y", "root", "root", "t1", 1);
        no_usage["payload"]["usage"] = Value::Null;
        assert!(fold(&[meta("root", "root", json!("cli")), no_id, no_usage]).is_empty());
    }
}
