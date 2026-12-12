//! Per-response token usage from Google Antigravity transcripts.
//!
//! Antigravity hooks carry no token counts, but the `transcript.jsonl` they
//! name does: every `PLANNER_RESPONSE` step records its `step_index`, `model`,
//! `created_at`, `status`, and per-call `input_tokens` (uncached),
//! `cache_read_tokens`, and `output_tokens` (inclusive of thinking). Every
//! `CHECKPOINT` compaction step also records `input_tokens`,
//! `cache_read_tokens`, and `output_tokens`.
//!
//! Reading is incremental from a stored byte offset, consumes complete lines
//! only, and is bounded per hook in bytes and in responses. Only counts,
//! enumerations, timestamps, and identifiers leave this module; no content,
//! thinking, tool call, error, or path data is kept or sealed.

use crate::transcript_usage::{file_id, parse_utc_timestamp, Batch, Limits, Response};
use gently_core::Status;
use gently_harness::{Attrs, RequestIdentity, RequestParent, SpanOp};
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAX_TOKEN_COUNT: u64 = 1_000_000_000_000;

/// Read complete lines of an Antigravity `transcript.jsonl` from `from` (from 0
/// when the file is not the one `known_file` names, or shrank) up to `limits`,
/// returning one response per `step_index`, the last line of each winning.
pub fn read(
    path: &Path,
    from: u64,
    known_file: Option<&str>,
    limits: Limits,
    conversation_id: &str,
    parent: &RequestParent,
    fallback_model: Option<&str>,
) -> std::io::Result<Batch> {
    let mut file = crate::local_raw::open_regular_owned_file(path).map_err(|err| {
        let kind = err
            .downcast_ref::<std::io::Error>()
            .map_or(std::io::ErrorKind::InvalidInput, std::io::Error::kind);
        std::io::Error::new(kind, err.to_string())
    })?;
    let file_id = file_id(&mut file)?;
    let len = file.metadata()?.len();
    let start = match known_file {
        Some(known) if known == file_id && from <= len => from,
        _ => 0,
    };
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    file.take(limits.bytes.min(len - start))
        .read_to_end(&mut buf)?;
    let (responses, consumed) =
        responses_from_lines(&buf, limits, conversation_id, parent, fallback_model);
    let consumed = match consumed {
        0 if buf.len() as u64 >= limits.bytes && !buf.contains(&b'\n') => buf.len(),
        n => n,
    };
    Ok(Batch {
        responses,
        next_offset: start + consumed as u64,
        file_id,
    })
}

/// Responses from complete lines, one per `step_index` in first-seen order,
/// stopping before the line that would exceed the response bound. Returns
/// them with the number of bytes consumed.
pub fn responses_from_lines(
    bytes: &[u8],
    limits: Limits,
    conversation_id: &str,
    parent: &RequestParent,
    fallback_model: Option<&str>,
) -> (Vec<Response>, usize) {
    let mut found: Vec<(u64, Response)> = Vec::new();
    let mut last_model: Option<String> = None;
    let mut consumed = 0;
    while let Some(end) = bytes[consumed..].iter().position(|b| *b == b'\n') {
        let line = &bytes[consumed..consumed + end];
        if let Some((step, response)) = serde_json::from_slice::<Value>(line)
            .ok()
            .and_then(|val| {
                usage_op(
                    &val,
                    conversation_id,
                    parent,
                    &mut last_model,
                    fallback_model,
                )
            })
        {
            match found.iter().position(|(seen, _)| *seen == step) {
                Some(at) => found[at].1 = response,
                None if found.len() == limits.responses => break,
                None => found.push((step, response)),
            }
        }
        consumed += end + 1;
    }
    (found.into_iter().map(|(_, r)| r).collect(), consumed)
}

/// Extract one usage record from an Antigravity `PLANNER_RESPONSE` or
/// `CHECKPOINT` transcript line, keyed by `step_index`.
pub fn usage_op(
    line: &Value,
    conversation_id: &str,
    parent: &RequestParent,
    last_model: &mut Option<String>,
    fallback_model: Option<&str>,
) -> Option<(u64, Response)> {
    let conv = valid_token_str(conversation_id)?;
    let is_checkpoint = match line.get("type")?.as_str()? {
        "PLANNER_RESPONSE" => false,
        "CHECKPOINT" => true,
        _ => return None,
    };
    let step_index = line.get("step_index")?.as_u64()?;
    let model = match line.get("model").and_then(token) {
        Some(m) => {
            *last_model = Some(m.clone());
            Some(m)
        }
        None if is_checkpoint => last_model
            .clone()
            .or_else(|| fallback_model.and_then(concrete_model_token)),
        None => return None,
    };

    let mut counts: Vec<(&'static str, u64)> = Vec::with_capacity(3);
    for (field, attr_suffix) in [
        ("input_tokens", "input_tokens"),
        ("cache_read_tokens", "cache_read_input_tokens"),
        ("output_tokens", "output_tokens"),
    ] {
        if let Some(raw) = line.get(field) {
            if raw.is_null() {
                continue;
            }
            let count = raw.as_u64()?;
            if count > MAX_TOKEN_COUNT {
                return None;
            }
            counts.push((attr_suffix, count));
        }
    }
    if counts.is_empty() {
        return None;
    }

    let key = format!("ag:{conv}:{step_index}");
    let mut attrs: Attrs = vec![
        ("gently.event".into(), "TranscriptUsage".into()),
        ("gently.response_id".into(), key.clone()),
        ("gently.step_index".into(), step_index.to_string()),
        ("gently.usage.source".into(), "transcript".into()),
    ];
    if let Some(m) = model {
        attrs.push(("gently.model".into(), m));
    }
    if is_checkpoint {
        attrs.push(("gently.request_kind".into(), "compaction".into()));
    }
    for (attr_suffix, count) in counts {
        attrs.push((format!("gently.usage.{attr_suffix}"), count.to_string()));
    }

    let status = match line.get("status").and_then(Value::as_str) {
        Some("DONE") => Status::Ok,
        Some("ERROR") => Status::Error(None),
        _ => Status::Unset,
    };

    let op = SpanOp::ModelRequest {
        key,
        identity: RequestIdentity::Response,
        at_unix_nano: line
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_utc_timestamp),
        parent: parent.clone(),
        status,
        attrs,
    };
    Some((
        step_index,
        Response {
            session_id: None,
            op,
        },
    ))
}

/// Concrete model fallback (ignores placeholder `"auto"`).
pub fn concrete_model_token(value: &str) -> Option<String> {
    if value.eq_ignore_ascii_case("auto") {
        return None;
    }
    valid_token_str(value)
}

fn token(value: &Value) -> Option<String> {
    valid_token_str(value.as_str()?)
}

/// A short machine identifier: never free text or markup.
fn valid_token_str(value: &str) -> Option<String> {
    let ok = (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@[]".contains(&b));
    ok.then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript_usage::LIMITS;
    use serde_json::json;

    fn planner(step: u64, input: u64, cache_read: u64, output: u64, status: &str) -> Value {
        json!({
            "step_index": step,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": status,
            "created_at": "2026-12-12T01:24:28Z",
            "model": "gemini-4-neon-high",
            "input_tokens": input,
            "cache_read_tokens": cache_read,
            "output_tokens": output,
            "content": "synthetic private reply",
            "thinking": "synthetic private thinking",
            "tool_calls": [{"name": "run_command", "args": {"CommandLine": "secret"}}]
        })
    }

    fn checkpoint(step: u64, input: u64, cache_read: u64, output: u64) -> Value {
        json!({
            "step_index": step,
            "source": "SYSTEM",
            "type": "CHECKPOINT",
            "status": "DONE",
            "created_at": "2026-12-12T01:25:00Z",
            "input_tokens": input,
            "cache_read_tokens": cache_read,
            "output_tokens": output,
            "content": "synthetic private summary"
        })
    }

    fn attrs(op: &SpanOp) -> &Attrs {
        op.observation_attrs()
    }

    #[test]
    fn planner_and_checkpoint_emit_exclusive_usage_without_content() {
        let mut bytes = Vec::new();
        for value in [
            json!({"step_index": 0, "type": "USER_INPUT", "content": "private prompt", "created_at": "2026-12-12T01:24:27Z"}),
            planner(1, 12_618, 0, 229, "DONE"),
            json!({"step_index": 2, "type": "GENERIC", "content": "private tool result"}),
            planner(4, 2_727, 12_619, 374, "ERROR"),
            checkpoint(9, 11_037, 507_601, 4_498),
        ] {
            bytes.extend(serde_json::to_vec(&value).unwrap());
            bytes.push(b'\n');
        }
        let (responses, consumed) =
            responses_from_lines(&bytes, LIMITS, "conv-1", &RequestParent::Context, None);
        assert_eq!(consumed, bytes.len());
        assert_eq!(responses.len(), 3);

        let SpanOp::ModelRequest {
            key,
            identity,
            at_unix_nano,
            status,
            ..
        } = &responses[0].op
        else {
            panic!("expected ModelRequest")
        };
        assert_eq!(key, "ag:conv-1:1");
        assert_eq!(*identity, RequestIdentity::Response);
        assert_eq!(*at_unix_nano, Some(1_797_038_668_000_000_000));
        assert_eq!(*status, Status::Ok);
        for (k, v) in [
            ("gently.event", "TranscriptUsage"),
            ("gently.response_id", "ag:conv-1:1"),
            ("gently.step_index", "1"),
            ("gently.model", "gemini-4-neon-high"),
            ("gently.usage.source", "transcript"),
            ("gently.usage.input_tokens", "12618"),
            ("gently.usage.cache_read_input_tokens", "0"),
            ("gently.usage.output_tokens", "229"),
        ] {
            assert!(attrs(&responses[0].op).contains(&(k.into(), v.into())), "{k}");
        }

        // Second step is ERROR status.
        assert!(matches!(
            &responses[1].op,
            SpanOp::ModelRequest {
                status: Status::Error(None),
                ..
            }
        ));
        assert!(attrs(&responses[1].op)
            .contains(&("gently.usage.cache_read_input_tokens".into(), "12619".into())));

        // Third step is CHECKPOINT inheriting the last seen model.
        let cp_attrs = attrs(&responses[2].op);
        assert!(cp_attrs.contains(&("gently.response_id".into(), "ag:conv-1:9".into())));
        assert!(cp_attrs.contains(&("gently.request_kind".into(), "compaction".into())));
        assert!(cp_attrs.contains(&("gently.model".into(), "gemini-4-neon-high".into())));
        assert!(cp_attrs.contains(&("gently.usage.input_tokens".into(), "11037".into())));
        assert!(cp_attrs.contains(&(
            "gently.usage.cache_read_input_tokens".into(),
            "507601".into()
        )));
        assert!(cp_attrs.contains(&("gently.usage.output_tokens".into(), "4498".into())));

        let debug = format!("{responses:?}");
        assert!(!debug.contains("synthetic private"));
        assert!(!debug.contains("secret"));
    }

    #[test]
    fn checkpoint_uses_concrete_fallback_model_and_ignores_auto() {
        let line = checkpoint(5, 100, 200, 50);
        let mut last = None;
        let (_, with_concrete) = usage_op(
            &line,
            "conv-1",
            &RequestParent::Context,
            &mut last,
            Some("gemini-4-neon-high"),
        )
        .unwrap();
        assert!(attrs(&with_concrete.op)
            .contains(&("gently.model".into(), "gemini-4-neon-high".into())));

        let (_, with_auto) = usage_op(
            &line,
            "conv-1",
            &RequestParent::Context,
            &mut last,
            Some("auto"),
        )
        .unwrap();
        assert!(!attrs(&with_auto.op).iter().any(|(k, _)| k == "gently.model"));
    }

    #[test]
    fn rejects_invalid_models_oversized_counts_and_missing_usage() {
        let mut last = None;
        let mut bad_model = planner(1, 10, 0, 5, "DONE");
        bad_model["model"] = json!("<synthetic>");
        assert!(usage_op(&bad_model, "c1", &RequestParent::Context, &mut last, None).is_none());

        let mut huge = planner(2, MAX_TOKEN_COUNT + 1, 0, 5, "DONE");
        assert!(usage_op(&huge, "c1", &RequestParent::Context, &mut last, None).is_none());
        huge["input_tokens"] = json!(-5);
        assert!(usage_op(&huge, "c1", &RequestParent::Context, &mut last, None).is_none());

        let no_usage = json!({
            "step_index": 3,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-4-neon-high",
            "status": "DONE"
        });
        assert!(usage_op(&no_usage, "c1", &RequestParent::Context, &mut last, None).is_none());

        // CANCELED maps to Status::Unset.
        let canceled = planner(4, 100, 50, 20, "CANCELED");
        let (_, resp) = usage_op(&canceled, "c1", &RequestParent::Context, &mut last, None).unwrap();
        assert!(matches!(
            resp.op,
            SpanOp::ModelRequest {
                status: Status::Unset,
                ..
            }
        ));
    }

    #[test]
    fn incremental_read_respects_cursor_file_id_and_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let first = serde_json::to_string(&planner(1, 100, 0, 10, "DONE")).unwrap();
        let second = serde_json::to_string(&planner(4, 50, 100, 20, "DONE")).unwrap();
        std::fs::write(&path, format!("{first}\n{second}")).unwrap();

        let batch = read(&path, 0, None, LIMITS, "c1", &RequestParent::Context, None).unwrap();
        assert_eq!(batch.responses.len(), 1, "unterminated line waits");
        assert_eq!(batch.next_offset, first.len() as u64 + 1);

        std::fs::write(&path, format!("{first}\n{second}\n")).unwrap();
        let next = read(
            &path,
            batch.next_offset,
            Some(&batch.file_id),
            LIMITS,
            "c1",
            &RequestParent::Context,
            None,
        )
        .unwrap();
        assert_eq!(next.responses.len(), 1);
        assert_eq!(next.next_offset, (first.len() + second.len() + 2) as u64);

        let tiny = Limits {
            bytes: 8,
            responses: 10,
        };
        let skipped = read(&path, 0, None, tiny, "c1", &RequestParent::Context, None).unwrap();
        assert_eq!((skipped.responses.len(), skipped.next_offset), (0, 8));
    }
}
